## How codemine works

### Workspace

Everything that must survive the container lives in the workspace volume:
settings, the CLIProxyAPI config and login, `ledger.json`, `deliveries.json`,
`heads.json`, `notes/`, `signing/id_ed25519`, and the user's `tasks.md`.
Repository clones live there too but are recloned fresh on every start, so one
runner owns a workspace: a second runner pointed at the same one refuses to
start rather than clearing the clones and turn logs the first is using.

Clones keep their build caches (ignored files) between turns. Before each
turn, if the workspace's filesystem has less than 5 GiB free (a fixed floor,
not a setting), the runner reclaims space in this order:
leftover `scratch/`, then clones of repositories that are no longer enabled
(or that belong to another forge), then the ignored files of the remaining
clones, least recently used first. It never deletes the codegraph index. It
stops as soon as free space is back above the floor. If that still isn't
enough, turns are held with a blocker until space is freed by hand.

Each clone is indexed with codegraph before its turn, unless it has more than
20,000 tracked files: past that the index costs more than it saves. A sync that
finds the index locked waits up to a minute for whatever holds it rather than
rebuilding, and a turn whose clone has no current index isn't told to use one.

### Proxy

Agents go through CLIProxyAPI (default `http://127.0.0.1:8317`, which the
Docker image runs). Until it answers, codemine stays unconfigured and runs no
turns. opencode's stock `anthropic`, `openai` and `google` providers are all
pointed at it (`proxy::ROUTES`), each on its own API shape; any other provider
resolves through opencode's own auth. With the management key set, the UI
polls the account's 5-hour and 7-day usage through the proxy every five
minutes while the page is open; only Claude logins report usage, so other
logins show no bars.

The settings pick a provider, not a model. `ranking.txt` lists each
provider's models best first, each tagged `greater` or `lesser`; before every
turn codemine takes the first of each tier that both opencode and the proxy
offer (`models::resolve`). Turns run on the greater one unless the chooser
(see *Choosing turns*) picks the lesser, and the chooser runs on the lesser.
A model opencode refuses during a turn is passed over for the next one down
until restart. A new model release runs only once it is added to
`ranking.txt`.

rtk savings are estimated at 4 bytes per token: the percentage is reliable, the
token counts approximate.

### Scheduling and limits

- The schedule only gates when automatic turns _start_, read against the
  container's clock. Forge-requested turns (review requests, comments on the
  bot's PRs) start whenever they arrive: those of the tasks triggered by
  `pr_review`, `pr_comment` or `issue_comment`.
- The rate limit (_N_ tasks per rolling _W_ ≤ 24 hours) applies to all turns,
  but only turns that make real changes count; skipped, failed, timed-out and
  cancelled ones don't.
- Pause lets the running turn finish and blocks every other turn, queued ones
  included. It isn't persisted across restarts.

### Queued turns

- A queued turn runs next, after the running turn and once the rate limit has
  room, but ignores the schedule, the task's triggers and what it has already
  passed on. A task that only forge triggers start, with nothing for any of
  them to act on (e.g. `rebase` with no conflicting PR), is dropped with a
  warning.
- `POST /api/run` with `{"task": "docs", "repo": "owner/name"}` queues a turn
  even if the task is off for that repository.
- A queued turn can be cancelled from its row, like the running one. One asked
  for by name just leaves the queue. One a forge notification queued also has
  that repository's unread PR and issue threads marked read, since they would
  start the same turn at the next draw; a pending review request is not
  withdrawn by that and still gets its `review` turn. `POST /api/unqueue`
  takes the row as `/api/status` lists it under `requested` or `notified`.
- `codemine --once --task docs --repo owner/name` runs exactly that turn and
  exits.

### Forge commands

When enabled, a comment line starting with the bot's mention and a task name
queues that task on the comment's repository. Whatever follows the task name
(on that line and after) is passed to the turn with a link back to the comment.
The bot reacts with 👀 and marks the notification read once queued. Only
accounts with write access are obeyed; the bot's own comments, quoted lines and
code blocks are never read as commands; a mention followed by anything that
isn't a task name is left for `feedback`. Commands arrive on the notification
feed, polled once a minute.

`respond` does another task's work inline when a comment or issue asks for it,
provided that task is on for the repository and isn't `review` (which gets its
own turn).

### Cross-repository changes

A turn starts on one repository, but a change that can't be made whole there
(a fix that belongs in a library another repository owns, a consumer that has
to move with it) may be carried into the other enabled repositories, as a PR of
its own on each. The prompt lists them; with only one repository enabled it
doesn't raise the subject.

- The agent clones the ones it needs into `scratch/<turn id>/` in the
  workspace, never into the other repository's own clone, which the next turn
  drawn there resets. The directory is removed when the turn ends.
- Whether anyone answers review comments on such a PR is up to the tasks
  enabled on the repository it was opened on.

### Deliveries

After a turn, the runner asks the forge which PRs and issues the bot's account
opened since the turn started, on the turn's repository and on every other
enabled one; all of them count as that turn's. Open ones are rechecked about
hourly until merged or closed, and the outcome is kept in `deliveries.json`.

Each delivery gets one turn receipt from the turn that opened it, titled
`codemine: <task>`; there is no setting for it. The runner
(not the agent) appends it to the PR's or issue's description, below a rule,
rather than commenting, so it notifies nobody. An agent that later rewrites the
description is told to carry the receipt over.

When the hourly check first finds a PR settled, its head branch is deleted once.
It is kept if it lives in a fork, is the default or a protected branch, has
commits the PR doesn't, or heads another open PR. A failed deletion is logged
and not retried. Only PRs recorded in `deliveries.json` are covered.

### Triggers

Each task declares what gives it a turn with `<!-- trigger: … -->` lines under
its heading in `commands/sweep.md`, one trigger per line; the lines are
stripped from the prompt. A task with no such line is `random`.

- `pr_comment`, `issue_comment`: an unread notification thread on one of the
  repository's PRs or issues (`respond` has both). A thread about anything
  else, a commit or a release, triggers nothing. Neither does one that only
  says its PR or issue was merged or closed, with no comment since the bot's
  own last: the runner marks it read without a turn. Only Gitea's feed names
  the state, so on GitHub and GitLab such a thread still gets its turn.
- `pr_review`: an open PR the bot is a pending requested reviewer on
  (`review`). Submitting a review clears the request.
- `pr_conflict`: one of the bot's own open PRs conflicts with its base
  (`rebase`). No forge announces that on all three, so it is read off the PR
  listing.
- `issue_activity`: an open issue the bot owes an answer (`triage`): one where
  the newest comment, or the issue itself when it has none, isn't the bot's.
  Issues assigned to the bot are `respond`'s and left out. Who had the last
  word is remembered per issue and `updated_at` for the life of the process,
  so a draw pays one comment read per issue that moved.
- `push`: the repository's default branch is at a commit the task hasn't had a
  turn at (`simplify`): a push, a merge, the bot's own PRs landing. Several
  pushes between two draws are one turn.
- `daily`, `weekly`, `monthly`: 1, 7 or 30 days since the task's last turn on
  the repository started, whatever became of that turn (`roleplay` is daily,
  `bump` and `audit` weekly). A task that has never run there is due at once.
- `random`: the weighted draw (every other built-in task).

A forge trigger fires once per event. Each thread, PR and issue it reads has a
version (the thread's stamp, the PR's head commit, the issue's `updated_at`),
and a turn that reports nothing to do has passed on everything it was shown:
none of it gives the task another turn on that repository until its version
moves. A turn that changed something passes on nothing, so whatever it left
behind (a backlog `triage` stopped short of) fires once more, and a turn that
failed, timed out or was cancelled is retried. What a task has passed on is
kept per task and repository, in memory only: after a restart everything still
on the forge fires once again.

`push` differs on both counts, because a default branch never leaves the
forge. A turn that changed something has answered for the commit as much as
one that skipped, so a push gets one turn rather than turn after turn for as
long as each finds something; and the commit is kept in `heads.json`, so a
restart doesn't give every `push` task a turn on every repository. A workspace
with no `heads.json` yet does exactly that, once.

After a completed or skipped turn the runner marks read the unread threads
the task's comment triggers showed it when the turn began, so a thread gets
one answered turn and stays answered across restarts. A thread that moved
while the turn ran is left unread for the next turn. The first task to answer
for a thread clears it, so two tasks sharing a comment trigger on a repository
don't both get a turn for it.

Nothing happens to make a `random` task actionable, so it is rested instead: a
turn of one that reports nothing to do takes the task out of the random draw
on that repository for an hour, and for twice as long each time it does so
again in a row, up to a day. A completed turn clears the count. Anyone but the
bot doing something on the repository ends the rest early, and a queued turn
ignores it. Forge and timed triggers never rest.

### Turn notes

Each turn reads and updates three notes files, from the widest to the
narrowest:

- `notes/environment.md`, shared by every turn: what is true of the runner
  (tools on and off the PATH, commands `rtk` or the forge CLI mangle).
- `notes/<forge>/<owner>/<repo>/.repository.md`, shared by every task on the
  repository: how to build and test it, its standing warnings. A dot starts
  no task slug, so no task's file can take that name.
- `notes/<forge>/<owner>/<repo>/<task>.md`, the (task, repository)'s own: what
  it covered and left open.

The agent is told to put each fact once, in the widest file it holds for, to
edit the two shared files in place and to rewrite its own. After each turn
all three are cut to their first 8 KiB of whole lines.

Notes are for what a turn covered and found. Whether the next turn runs is the
runner's call, so the prompt tells the agent not to leave "skip unless the
branch moves" behind, nor to obey one it finds. The settings page can clear
every notes file at once (`DELETE /api/notes`), after which each task's next
turn on each repository starts as its first did.

### Choosing turns

Inside the schedule's window, with no turn asked for by name, the chooser
picks the next turn (`chooser`): an `opencode run` on the provider's lesser
model with every permission denied, started in `chooser/cwd` with an opencode
data directory of its own (`chooser/data`, emptied before each run, so its
tokens are never counted as a turn's). Its prompt lists every enabled (task,
repository) pair with what the forge shows the task there (new items, and how
many it passed on), its ledger history, whether it is due or resting, the head
of its notes, the task's description and triggers, and when a person was last
active on each repository. It answers with one JSON line naming a pair and
`greater` or `lesser` for the turn's model, or `null` for nothing. Review
requests get no special case; the prompt tells it to rank waiting people first.

- It is asked while each turn runs, for the turn after it, so the answer is
  waiting when the turn ends. Forge activity queued after it answered wakes
  it: the next pass asks again instead of using the stored pick.
- An answer of nothing stands for 30 minutes, cut short by forge activity.
- No usable answer (an error, 3 minutes without one, a line that isn't JSON, a
  pair that doesn't run) falls back to the draw below for that pass.
- Off hours, and for named requests, the queues and the draw decide as before.
- What it last printed is in `chooser/answer.log` and `chooser/stderr.log`.

### Drawing turns

The fallback when the chooser gives no usable answer, and the whole pick off
hours. Each pass asks three things in order, and the first with an answer
gets the turn. A task with several triggers is asked about under each.

1. Forge triggers: every enabled pair with one is probed, review requests
   first and the rest in a shuffled order; the first that fires wins.
2. Timed triggers: of the pairs that are due, the one furthest past its period.
3. `random`: a turn is drawn from the pairs that aren't resting, weighted by
   how long the (task, repository) pair has gone without a turn (up to a week)
   and how often its turns completed rather than skipped. Never-run pairs
   outrank just-run ones and skipping pairs sink.

A pool with nothing left to do goes idle instead of drawing its least bad pair
every minute. History lives in `ledger.json`.

Each random pair's weight is then multiplied by up to 10× for activity on the
repository (anyone but the bot or a `[bot]` app), fading to nothing over three
days. A repository's feed is read at most every ten minutes, only when nothing
ahead of the random draw had work; an unreadable feed gives no boost.

### Custom tasks

`tasks.md` in the workspace uses the same format as `commands/sweep.md`: a
`## "slug"` heading per task followed by its instructions. A built-in slug
appends to that task (and replaces its triggers if any are declared); any
other slug is a new task. New slugs are limited to ASCII letters, digits, `-`
and `_`. `$2`, `$3` and `$4` are filled with the repository, forge and clone.
Content outside a task section is ignored. The file is read once at startup,
and a parse failure stops startup.

### Signing

Commits and tags are signed with `signing/id_ed25519` when enabled. It's off by
default because GitHub marks signatures it can't match to the account as
_Unverified_. Requires `ssh-keygen`; when signing can't work, turns are held
and the settings say why.

### Priority

codemine deliberately doesn't throttle itself. Users lower its priority where
it's started (nice, systemd, docker), and every child process inherits it.

## TODO list

- Better markdown rendering of the turn log
