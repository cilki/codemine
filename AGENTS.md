## How codemine works

### Workspace

Everything that must survive the container lives in the workspace volume:
settings, the CLIProxyAPI config and login, `ledger.json`, `deliveries.json`,
`history.json` with the turn `logs/` it points at, `notes/`,
`signing/id_ed25519`, and the user's `tasks.md`. Repository clones live there
too but are recloned fresh on every start, so one runner owns a workspace: a
second runner pointed at the same one refuses to start rather than clearing
the clones and turn logs the first is using.

`history.json` holds the page's turn list (the last 200 turns), its totals, and
the rate limit's recent completions, so a restart keeps all three: a restart
mid-window doesn't hand out a fresh set of N tasks. It is rewritten after each
turn; a file that can't be read is logged and started over. At startup, logs
no kept turn points at (a turn the process died during, say) are deleted.

Clones keep their build caches (ignored files) between turns. A background
thread clears what turns leave behind, during turns too:

- Once an hour, whatever has gone unused for 3 days, however much space is
  free: the ignored files of clones, whole clones of repositories that are no
  longer enabled (or that belong to another forge), leftover `scratch/`
  directories, and each file or directory in `/tmp/opencode` (`$TMPDIR`'s, if
  set) and `/var/tmp/opencode`.
- When the workspace's filesystem has less than 5 GiB free, which is checked
  every 15 seconds, all of that whatever its age. If that isn't enough it
  tries again every five minutes. Turns still start.

Both figures are fixed, not settings. A running turn's clone and scratch
directory are left alone, and so is anything in the temporary directories that
changed since it began (since the longest-running one did, with several); a
tool an earlier turn left there can go while it runs if space is low. An entry
with something mounted in it is never removed, nor is the codegraph index of an
enabled repository. The temporary directories are shared with any other
opencode the same user runs on the host.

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

The settings pick a provider and, with a two-handled slider, optionally its
greater and lesser models. `ranking.txt` lists each provider's models best
first, each tagged `greater` or `lesser` and followed by its efforts, the
default one marked `*`; before every turn codemine takes, for each tier, the
picked model, or without a pick the first of that tier, out of those both
opencode and the proxy offer (`models::resolve`). A handle left on
the default stores no pick, so it moves on to newer models, and a pick that
can't run falls back to the default without being forgotten. Turns run on the greater one unless the chooser
(see *Choosing turns*) picks the lesser, and the chooser runs on the lesser.
opencode is asked for its models at startup and again after a failed turn or
chooser run, so one it drops gives way to the next one down. A new model release
runs only once it is added to `ranking.txt`.

A turn runs at its model's default effort, kept within the range a second
two-handled slider sets: a default outside it is moved to the nearer end
(`ModelEffort::within`). The range holds for both models, so for the chooser
too, and only the settings have a say: a task can't ask for an effort. A model
without the effort that leaves runs at the nearest below it in the range, else
at its lowest in the range; one with none in the range runs at the nearest below
the range, or at its lowest. A handle at its end of the slider stores no bound.

The effort reaches opencode as a variant (`Version::model_args`), the default
one included: without a variant opencode leaves thinking off on the older Claude
models. opencode 2.x fails a run on a variant it doesn't know, so `ranking.txt`
lists only efforts opencode has for the model.

rtk savings are estimated at 4 bytes per token: the percentage is reliable, the
token counts approximate.

### Scheduling and limits

- The schedule only gates when automatic turns _start_, read against the
  container's clock. Forge activity (review requests, comments on the bot's
  PRs) still has the chooser asked off hours, told that only someone waiting
  justifies a turn, and a turn asked for by name runs whenever.
- The rate limit (_N_ tasks per rolling _W_ ≤ 24 hours) applies to all turns,
  but only turns that make real changes count; skipped, failed, timed-out and
  cancelled ones don't.
- Pause lets the turns already running finish and blocks every other turn,
  queued ones included. It isn't persisted across restarts.
- Turns run one at a time unless **Turns at once** is raised (1–4). Each turn
  then runs on a repository of its own: a repository with a turn under way is
  left out of the pick, and anything queued for it waits until that turn is
  over. Running turns count against the rate limit as if they had already
  completed, so turns started side by side never add up to more than it allows.

### Queued turns

- A queued turn runs next, as soon as a slot is free, the rate limit has room
  and any turn already running on its repository is over, but ignores the
  schedule, the chooser and what the task has already passed on: it always
  runs.
- `POST /api/run` with `{"task": "docs", "repo": "owner/name"}` queues a turn
  even if the task is off for that repository.
- A queued turn can be cancelled from its row, like the running one. One asked
  for by name just leaves the queue. One a forge notification queued also has
  that repository's unread PR and issue threads marked read, since the chooser
  would be shown them again at the next pass; a pending review request is not
  withdrawn by that, and the chooser still sees it. `POST /api/unqueue`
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

### Working reaction

While a turn set off by forge notifications runs, the PRs and issues it answers
carry the bot's 👀: those of the threads the chooser named, and the one a forge
command was commented on. It is removed when the turn ends, however it ends. (The
👀 on a command's own comment stays: it marks the command as taken.)

- If the runner itself is killed mid-turn the reaction is left behind. The
  threads are still unread, so the turn that answers them next clears it; one
  left by a forge command stays until removed by hand.
- GitLab gets none: reacting there marks the bot's to-do items on the issue or
  merge request as done, and a turn that then failed would never be retried.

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

Every turn nobody asked for by name is picked by the chooser (`chooser`): an
`opencode run` on the provider's lesser model with every permission denied,
started in `chooser/cwd` with an opencode data directory of its own
(`chooser/data`, emptied before each run, so its tokens are never counted as a
turn's). Its prompt has each task's description, then each enabled repository
with what the forge shows there (`probe`), then every enabled (task,
repository) pair with its ledger history (`ledger.json`), what it passed on,
and the head of its notes. It answers with one JSON line naming a pair,
`greater` or `lesser` for the turn's model, and the notification threads the
turn answers; or `null` for nothing. Review requests get no special case; the
prompt tells it to rank waiting people first.

- Per repository it is shown the unread notification threads about PRs and
  issues (with their number and title), the PRs the bot is a pending
  requested reviewer on, the bot's own open PRs that conflict with their base,
  the open issues owed an answer (newest word not the bot's, not assigned to
  it), when the default branch's newest commit was made, and when a person
  (anyone but the bot or a `[bot]` app) was last active there. Who had the
  last word on each issue is remembered per `updated_at`, so a reading pays
  one comment read per issue that moved; the activity feed is read at most
  every ten minutes.
- How often a task is due is in its description ("about once a week",
  "each time the default branch moves"); the chooser compares that with the
  pair's last turn and the branch's last move.
- Each item has a version (a thread's stamp, a PR's head commit, an issue's
  `updated_at`). A turn that reports nothing to do has passed on everything
  its repository showed when it started, and the chooser is told so for that
  pair until the item moves. A turn that changed something passes on
  nothing; a failed, timed-out or cancelled one leaves things as they were.
  This is kept in memory only.
- After a completed or skipped turn the runner marks read the threads the
  chooser named, as they stood when the turn began; the turn's prompt lists
  them. A thread that moved while the turn ran is left unread.
- It is asked while each turn runs, for the turn after it, so the answer is
  waiting when the turn ends. Forge activity queued after it answered wakes
  it: the next pass asks again instead of using the stored pick.
- While its model runs, the page's turns list is topped by a `choosing` row
  with the time it has taken, and between turns the runner tile says so too.
  `/api/status` has the epoch it started at as `choosing`, else `null`.
- With **Turns at once** above 1 it is shown only the repositories no other
  turn is running on, and a pick on a repository that has become busy since
  is asked again rather than started. Queued activity on a busy repository
  neither wakes it nor is answered by it: it waits for that turn to end. Its
  model runs once at a time: a second ask waits for the first to finish.
- An answer of nothing stands for 30 minutes, cut short by forge activity.
- No usable answer (an error, 3 minutes without one, a line that isn't JSON, a
  pair that doesn't run) takes no turn; the next pass asks again, backing off
  like a pass with nothing to do.
- Off hours it is asked only when forge activity wakes it.
- What it last printed is in `chooser/answer.log` and `chooser/stderr.log`.

### Custom tasks

`tasks.md` in the workspace uses the same format as `commands/sweep.md`: a
`## "slug"` heading per task followed by its instructions, which the chooser
reads too, so say there how often the task is worth a turn. A built-in slug
appends to that task; any other slug is a new task. A leftover
`<!-- trigger: … -->` line is dropped with a warning. New slugs are limited to ASCII letters, digits, `-`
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
