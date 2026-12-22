<p align="center">
	<img src="https://raw.githubusercontent.com/cilki/cilki/master/emblems/codemine.svg" style="width:90%; height:auto;"/>
</p>

![License](https://img.shields.io/github/license/cilki/codemine)
![Stars](https://img.shields.io/github/stars/cilki/codemine?style=social)

<hr>

**codemine** runs agents on repos while you're away, delivering tested PRs and
helpful issues.

![](.github/images/main.png)

Each "turn" does one of the following on a repo:

| Task        | What it does                                                                               |
| ----------- | ------------------------------------------------------------------------------------------ |
| `respond`   | Responds to reviewer comments on its PRs and opens PRs for issues it's assigned            |
| `rebase`    | Resolves merge conflicts on its own PRs, or closes PRs that have gone obsolete             |
| `review`    | Reviews any PR it's asked to review, commenting inline and approving or requesting changes |
| `triage`    | Answers open issues it hasn't replied to, and closes ones that are done or no longer valid |
| `bump`      | Updates dependencies, handling any migration issues                                        |
| `simplify`  | Removes dead code, simplifies implementations, drops trivial tests                         |
| `todo`      | Handles a TODO comment in the code, or an item from the repo's `AGENTS.md` TODO list       |
| `roleplay`  | Runs the project like a user would, fixing what breaks along the way                       |
| `benchmark` | Runs the project like a user would, searching for performance improvements                 |
| `audit`     | Evaluates the security of the project                                                      |
| `docs`      | Fixes outdated docs                                                                        |
| `coverage`  | Improves test coverage                                                                     |
| `mutation`  | Mutates load-bearing code to find gaps the test suite misses                               |
| `feature`   | Proposes a new feature as an issue, leaving the call to you                                |

### Motivation

I wanted an asynchronous process that uses some of my spare tokens to regularly
clean up the code I'm generating "in the foreground". Originally I tried
openclaw, but I found the messaging system unwieldly and annoying. I just want
to check my open PRs once a day, merge anything I think is ready and comment
feedback when the AI is going in the wrong direction.

Further, I wanted a simple web interface that I could use to adjust rate limits
and decide what types of tasks the AI should work on.

I'm running **codemine** on a Raspberry Pi 5 (onboard SSD rather than SD card)
to great success. I tried lesser hardware, but it often became unresponsive
during `cargo test`, `nix-shell`, etc. The pi can only reach my private gitea
instance which I mirror to Github.

Here's an example of a PR I got to simplify one of my crates:

```
## Remove dead code and a redundant test

`cibox` is a library crate where nearly everything is `pub`, so the compiler
never warns about unreachable items — several helpers, methods, fields, and an
enum variant accumulated with no call site anywhere in the workspace. This PR
removes them (all pure deletions, no behavior change) plus one test that adds
no coverage.

### What was removed

...

### Scope

The preset-detection subsystem is intentionally left untouched (per the
discussion on #2, it's slated to be wired into the UI). The pre-existing
`manual_strip` clippy warnings in the YAML highlighter are left to #5.

### Verification

- `cargo check --workspace --all-targets` — clean
- `cargo test --workspace` — 78 passed, 0 failed

Net diff: 116 deletions across 7 files.

---

Session time: ~8 minutes. Token usage: ~70k tokens.
```

If I had some concerns or just wanted to revise the agent's changes, I could
comment on the PR and @codemine would reply, make further commits, etc.

### Getting started

Run the [Docker Hub image](https://hub.docker.com/r/cilki/codemine) with the
workspace on a volume:

```sh
docker run -d --name codemine \
  -p 8080:8080 \
  -p 127.0.0.1:54545:54545 \
  -p 127.0.0.1:1455:1455 \
  -p 127.0.0.1:51121:51121 \
  -e TZ=America/Chicago \
  -v codemine:/workspace \
  cilki/codemine
```

Set `TZ` to your own zone; the schedule follows the container's clock. The web
UI is unauthenticated, so only publish port 8080 on a network you trust.

Agents are routed through
[CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI), which the container
runs alongside **codemine**. Log in to your AI provider once; the tokens persist
on the volume:

```sh
docker exec -it codemine cliproxyapi \
  -config /workspace/cliproxyapi/config.yaml -claude-login -no-browser
```

For other providers, swap `-claude-login` for `-codex-login` (OpenAI) or
`-antigravity-login` (Google). `-codex-device-login` skips the callback port
entirely. The published `54545`, `1455` and `51121` ports are the Claude, Codex
and Antigravity login callbacks; you only need the one for the provider you
use.

Open the URL it prints and approve the login. Then open http://localhost:8080 to
pick the provider you logged into, add a forge token, and enable some
repositories.

### Features

- **Gitea, GitHub, or GitLab**, with tasks toggled per repository.
- **Scheduling and rate limits**: a daily window for automatic turns, and at
  most _N_ completed tasks per rolling _W_ hours.
- **On-demand turns** from the web UI, or by commenting `@codemine <task>` on an
  issue or PR. A turn still waiting can be cancelled.
- **Custom tasks** written in markdown, alongside or extending the built-in
  ones, each started by the triggers it names: a comment, a review request, a
  conflict, a new issue, a push, a daily, weekly or monthly clock, or a random
  draw.
- **Signed commits** with a key **codemine** generates.
- **Turn receipts**: every PR and issue a turn opens is linked from the turn and
  has what it cost added to its description. Branches are cleaned up once their
  PR settles.
- **Token thrift**: a comment, review request, conflict, issue or push gets one
  turn rather than one per look, a merge nobody commented on gets none, each
  turn leaves notes for the next, and a cheap model picks the next turn from
  what each task has found lately.
  Optional [codegraph](https://github.com/colbymchenry/codegraph) and
  [rtk](https://github.com/rtk-ai/rtk) support cut token usage further.
