## How codemine works

### Workspace

Everything that must survive the container lives in the workspace volume:
settings, the CLIProxyAPI config and login, `skips.json`, `ledger.json`,
`deliveries.json`, `notes/`, `signing/id_ed25519`, and the user's `tasks.md`.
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

### Proxy

Agents go through CLIProxyAPI (default `http://127.0.0.1:8317`, which the
Docker image runs). Until it answers, codemine stays unconfigured and runs no
turns. opencode's stock `anthropic`, `openai` and `google` providers are all
pointed at it (`proxy::ROUTES`), each on its own API shape; any other provider
resolves through opencode's own auth. With the management key set, the UI
polls the account's 5-hour and 7-day usage through the proxy every five
minutes while the page is open; only Claude logins report usage, so other
logins show no bars.

rtk savings are estimated at 4 bytes per token: the percentage is reliable, the
token counts approximate.

### Scheduling and limits

- The schedule only gates when automatic turns _start_, read against the
  container's clock. Forge-requested turns (review requests, comments on the
  bot's PRs) start whenever they arrive.
- The rate limit (_N_ tasks per rolling _W_ ≤ 24 hours) applies to all turns,
  but only turns that make real changes count; skipped, failed, timed-out and
  cancelled ones don't.
- Pause lets the running turn finish and blocks every other turn, queued ones
  included. It isn't persisted across restarts.
- The open-PR budget (1–20) holds back tasks that would open another PR.
  `respond`, `rebase`, `review`, `triage` and `feature` are exempt, as is any custom task
  marked `<!-- delivers: issue -->` under its heading.

### Queued turns

- A queued turn runs next, after the running turn and once the rate limit has
  room, but ignores the schedule, the skip cache and the open-PR budget. A
  gated task with nothing to act on (e.g. `rebase` with no conflicting PR) is
  dropped with a warning.
- `POST /api/run` with `{"task": "docs", "repo": "owner/name"}` queues a turn
  even if the task is off for that repository.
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
- The open-PR budget is checked for the repository a turn is drawn on. A PR
  opened elsewhere isn't held back by that repository's budget, but counts
  toward it from then on.
- Whether anyone answers review comments on such a PR is up to the tasks
  enabled on the repository it was opened on.

### Deliveries

After a turn, the runner asks the forge which PRs and issues the bot's account
opened since the turn started, on the turn's repository and on every other
enabled one; all of them count as that turn's. Open ones are rechecked about
hourly until merged or closed, and the outcome is kept in `deliveries.json`.

Each delivery gets one turn receipt from the turn that opened it, naming the
task and the repository the turn ran on. The runner
(not the agent) appends it to the PR's or issue's description, below a rule,
rather than commenting, so it notifies nobody. An agent that later rewrites the
description is told to carry the receipt over.

When the hourly check first finds a PR settled, its head branch is deleted once.
It is kept if it lives in a fork, is the default or a protected branch, has
commits the PR doesn't, or heads another open PR. A failed deletion is logged
and not retried. Only PRs recorded in `deliveries.json` are covered.

### Skip cache

A turn that reports nothing to do remembers the state it answered for, and the
task isn't drawn on that repository again until the state moves or the task's
instructions change. Each task declares its basis with a `<!-- cache: … -->`
line under its heading in `commands/sweep.md`; the line is stripped from the
prompt. Without one, a task is never cached.

- `head`: the default-branch commit (`simplify`, `benchmark`, `docs`,
  `coverage`, `mutation`, `audit`).
- `feed`: the newest unread notification thread (`respond`). Nothing unread
  means `respond` isn't drawn at all.
- `prs`: the set of the bot's conflicting PRs (`rebase`), which is also its
  precondition.
- `reviews`: the set of pending review requests (`review`), also its
  precondition. Submitting a review clears the request.
- `issues`: the open issues the bot owes an answer (`triage`), also its
  precondition: those where the newest comment, or the issue itself when it
  has none, isn't the bot's. Issues assigned to the bot are `respond`'s and
  left out. Who had the last word is remembered per issue and `updated_at`
  for the life of the process, so a draw pays one comment read per issue
  that moved.

Any other outcome retires the memory. `bump`, `todo`, `roleplay` and `feature`
can become actionable without anything observable moving, so they are never
cached. They are rested instead: a turn of one that reports nothing to do takes
the task out of the draw on that repository for an hour, and for twice as long
each time it does so again in a row, up to a day. A completed turn clears the
count. Anyone but the bot doing something on the repository ends the rest
early, and a queued turn ignores it. A custom task without a `cache` line is
rested the same way.

### Turn notes

Each (task, repository) has `notes/<forge>/<owner>/<repo>/<task>.md`. The agent
reads it before starting and rewrites it before signing off. After each turn
the file is cut to its first 8 KiB of whole lines.

### Drawing turns

Each pass first probes `respond`, `rebase`, `review` and `triage` on every
repository; the first with work gets the turn. Otherwise a turn is drawn from the rest,
weighted by how long the (task, repository) pair has gone without a turn (up to
a week) and how often its turns completed rather than skipped. Never-run pairs
outrank just-run ones; skipping pairs sink, and the ones the skip cache can't
hold back are rested (see above), so a pool with nothing left to do goes idle
instead of drawing its least bad pair every minute. History lives in
`ledger.json`.

Each pair's weight is then multiplied by up to 10× for activity on the
repository (anyone but the bot or a `[bot]` app), fading to nothing over three
days. A repository's feed is read at most every ten minutes, only when no
forge-driven task had work; an unreadable feed gives no boost.

### Custom tasks

`tasks.md` in the workspace uses the same format as `commands/sweep.md`: a
`## "slug"` heading per task followed by its instructions. A built-in slug
appends to that task (and replaces its cache basis if one is declared); any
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
