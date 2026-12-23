//! Prompts baked into the binary: the sweep prompt every turn sends, and the
//! forge skills installed into opencode's config directory at startup, so
//! the binary works without the image copying them.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::config::ForgeKind;

/// The prompt every turn runs, rendered by `sweep_prompt`. It is written as
/// an opencode command (front matter, `$1`–`$4`) but no longer installed as
/// one: `opencode run` dropped `--command`, so the runner fills it in itself.
pub const SWEEP: &[u8] = include_bytes!("../commands/sweep.md");

/// The forge's skill, installed under the forge's slug: the sweep prompt
/// names the skill to load by that slug, so the two can't drift apart, and a
/// new forge without one is a compile error rather than a missing file.
fn skill(kind: ForgeKind) -> &'static [u8] {
    match kind {
        ForgeKind::Gitea => include_bytes!("../skills/gitea/SKILL.md"),
        ForgeKind::Github => include_bytes!("../skills/github/SKILL.md"),
        ForgeKind::Gitlab => include_bytes!("../skills/gitlab/SKILL.md"),
    }
}

/// Where opencode looks for commands and skills: `$XDG_CONFIG_HOME/opencode`,
/// else `~/.config/opencode`.
pub fn opencode_config_dir() -> PathBuf {
    crate::config::xdg_dir("XDG_CONFIG_HOME", ".config").join("opencode")
}

/// opencode's config file. Three separate pieces of startup work edit it and
/// a fourth reads it, so the name lives here rather than in each of them.
fn opencode_json(dir: &Path) -> PathBuf {
    dir.join("opencode.json")
}

/// A JSON file as a `Value`. A file that isn't there — or is there and
/// holds nothing but whitespace, which is what a `touch` or an interrupted
/// write leaves — reads as an empty object: every caller only ever adds to
/// or subtracts from what it finds, so there is nothing to tell apart. Any
/// other unparseable file is an error naming it, because somebody wrote that
/// file and the alternative is `edit_json` answering a typo in it by
/// replacing the lot.
fn read_json(path: &Path) -> Result<serde_json::Value> {
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(serde_json::json!({}));
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_slice(&bytes).with_context(|| format!("{} is not valid JSON", path.display()))
}

/// Read a JSON file, let `edit` change what it found, and write it back when
/// — and only when — the edit changed something.
///
/// Nothing here owns a whole file: opencode's config carries the user's own
/// settings alongside the provider options and MCP entry codemine maintains.
/// So an already-correct file is left as it is, which is what lets it be
/// mounted read-only — the shape every deployment that configures opencode
/// itself has, and the reason `install_mcp` gives for not touching the file at all
/// when codegraph is missing.
///
/// The write goes through the same writer the settings and the draw ledger
/// use: a temp file beside the target, created owner-only and renamed into
/// place. Writing in place left the client key in a file the umask had made
/// world-readable, and a half-written config behind if the write failed
/// partway; neither window exists here, for any of the callers rather than
/// just the one that happens to carry the key.
fn edit_json(path: &Path, edit: impl FnOnce(&mut serde_json::Value)) -> Result<()> {
    let before = read_json(path)?;
    let mut after = before.clone();
    edit(&mut after);
    if after == before {
        return Ok(());
    }
    crate::workspace::write_json(path, &after)
}

/// The tasks that answer what the forge's activity brings in, a comment or
/// a review request, which the chooser gives a turn of their own as soon as
/// that activity lands.
const ANSWERING: [&str; 2] = ["respond", "review"];

/// The tasks a turn of `task` may take on as part of its own work: every
/// task in the pool that `enabled` says is ticked for the repository, less
/// `task` itself and the tasks in [`ANSWERING`]. The rest may wait a while
/// for a turn, so a `respond` turn that recognizes one of their jobs in a
/// comment or an assigned issue does it rather than leaving it for later.
pub fn other_tasks(task: &str, enabled: impl Fn(&str) -> bool) -> Vec<&'static str> {
    tasks()
        .iter()
        .map(|t| t.slug.as_str())
        .filter(|slug| *slug != task && !ANSWERING.contains(slug))
        .filter(|slug| enabled(slug))
        .collect()
}

/// The `$6` and `$7` a prompt carries: the other tasks, or the other
/// repositories, as a list of code spans, or `none`, so the sentence around
/// it reads either way.
fn code_list(names: &[&str]) -> String {
    if names.is_empty() {
        return "none".to_owned();
    }
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What fills in the sweep prompt's `$1`–`$9`, in that order.
pub struct Assignment<'a> {
    pub task: &'a str,
    pub repo: &'a str,
    /// The forge's slug, which is also the name of its skill.
    pub forge: &'a str,
    /// The clone the agent must work in.
    pub dir: &'a Path,
    /// The notes file earlier turns of this task on this repository left:
    /// see `workspace::notes_path`.
    pub notes: &'a Path,
    /// The tasks the turn may take on as part of its own: see
    /// [`other_tasks`].
    pub others: &'a [&'a str],
    /// The other repositories the turn may carry its change into: the rest
    /// of the pool. With none, the prompt doesn't raise the subject.
    pub repos: &'a [&'a str],
    /// Where the turn clones the ones it needs: see
    /// `workspace::scratch_dir`.
    pub scratch: &'a Path,
    /// The workspace's notes directory, which the prompt spells the shared
    /// notes files out from: see `workspace::notes_dir`.
    pub notes_dir: &'a Path,
    /// The unread notification threads the turn was picked for, which the
    /// runner marks read once it answers: see [`threads_section`].
    pub threads: &'a [crate::events::Thread],
}

/// The sweep prompt for one turn: `SWEEP`, with the user's own tasks merged
/// into its task sections, without its front matter, with
/// `$1`–`$9` replaced by the turn's [`Assignment`], and the paragraph between
/// the `codegraph` markers kept only when the tool it recommends is there to
/// use — `install_mcp` wires `codegraph_explore` in on the same condition,
/// and a prompt that prefers a tool the session doesn't have is a prompt the
/// agent has to read past. The paragraphs between the `repos` markers are
/// kept on the same terms: only when there is another repository to carry a
/// change into.
///
/// Replaced in a single pass, so a value that itself contains `$2` and the
/// like is inserted as it is rather than expanded again. A turn a forge
/// comment asked for gets a closing section quoting it (see
/// [`focus_section`]), and one the chooser picked for notification threads
/// a section listing them ([`threads_section`]), both added after the
/// replacement so nothing in them is expanded either.
pub fn sweep_prompt(
    turn: &Assignment,
    codegraph: bool,
    focus: Option<&crate::events::Focus>,
) -> String {
    let source = sweep().rendered.as_str();
    let dir = turn.dir.display().to_string();
    let notes = turn.notes.display().to_string();
    let others = code_list(turn.others);
    let repos = code_list(turn.repos);
    let scratch = turn.scratch.display().to_string();
    let notes_dir = turn.notes_dir.display().to_string();
    let args = [
        turn.task,
        turn.repo,
        turn.forge,
        dir.as_str(),
        notes.as_str(),
        others.as_str(),
        repos.as_str(),
        scratch.as_str(),
        notes_dir.as_str(),
    ];
    let mut prompt = String::with_capacity(source.len());
    let source = without_markers(strip_front_matter(source), "codegraph", codegraph);
    let source = without_markers(&source, "repos", !turn.repos.is_empty());
    let mut rest = source.as_str();
    while let Some(at) = rest.find('$') {
        prompt.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let arg = after
            .chars()
            .next()
            .and_then(|c| c.to_digit(10))
            .and_then(|n| args.get((n as usize).checked_sub(1)?));
        match arg {
            Some(value) => {
                prompt.push_str(value);
                rest = &after[1..];
            }
            None => {
                prompt.push('$');
                rest = after;
            }
        }
    }
    prompt.push_str(rest);
    if let Some(focus) = focus {
        prompt.push_str(&focus_section(focus));
    }
    if !turn.threads.is_empty() {
        prompt.push_str(&threads_section(turn.threads));
    }
    prompt
}

/// The section that tells a turn which unread notification threads it was
/// picked to answer, so it knows which the runner will mark read for it.
fn threads_section(threads: &[crate::events::Thread]) -> String {
    let mut section = String::from(
        "\n# Notifications\n\n\
         This turn was picked to answer these unread notification threads. The runner\n\
         marks them read once the turn ends with a marker, whichever marker it is:\n\n",
    );
    for thread in threads {
        let what = match thread.subject {
            crate::events::Subject::Pr => "PR",
            _ => "issue",
        };
        section.push_str(&format!("- thread {}: {what}", thread.id));
        if let Some(number) = thread.number {
            section.push_str(&format!(" #{number}"));
        }
        if !thread.title.is_empty() {
            section.push_str(&format!(" \"{}\"", thread.title));
        }
        section.push('\n');
    }
    section
}

/// The section that tells a turn a forge comment asked for it: who asked,
/// where, and what they wrote, quoted line by line so the comment reads as
/// the user's words rather than as more of the prompt.
fn focus_section(focus: &crate::events::Focus) -> String {
    let mut section = format!(
        "\n# Requested on the forge\n\n\
         @{} asked for this turn in {}.\n",
        focus.author, focus.url
    );
    if focus.text.is_empty() {
        section.push_str(
            "\nThey gave no further detail, so choose your target as usual. Reference\n\
             the issue or pull request they asked in from whatever you open.\n",
        );
        return section;
    }
    section.push_str("Their request, as they wrote it:\n\n");
    for line in focus.text.lines() {
        section.push_str(if line.is_empty() { ">" } else { "> " });
        section.push_str(line);
        section.push('\n');
    }
    section.push_str(
        "\nWork on that rather than choosing your own target, within the task's\n\
         rules. Reference the issue or pull request they asked in from whatever you\n\
         open. If the request doesn't apply to this task or repository, say so in a\n\
         comment there instead of skipping silently.\n",
    );
    section
}

/// The sweep command with its `<!-- name -->` … `<!-- /name -->` block
/// either kept (without the marker lines) or dropped whole, blank line after
/// it included. A source with no block, or a half of one, is returned as it
/// is.
fn without_markers(source: &str, name: &str, keep: bool) -> String {
    let (open, close) = (format!("<!-- {name} -->\n"), format!("<!-- /{name} -->\n"));
    let Some((before, rest)) = source.split_once(&open) else {
        return source.to_owned();
    };
    let Some((body, after)) = rest.split_once(&close) else {
        return source.to_owned();
    };
    match keep {
        true => format!("{before}{body}{after}"),
        false => format!("{before}{}", after.strip_prefix('\n').unwrap_or(after)),
    }
}

/// A markdown file without its leading `---` front-matter block, if it has
/// one, and without the blank lines that separated the two.
fn strip_front_matter(source: &str) -> &str {
    let Some(header) = source.strip_prefix("---\n") else {
        return source;
    };
    match header.find("\n---\n") {
        Some(end) => header[end + "\n---\n".len()..].trim_start_matches('\n'),
        None => source,
    }
}

/// Write the embedded skills under `dir`, overwriting whatever is there; the
/// binary is the source of truth.
pub fn install(dir: &Path) -> Result<()> {
    for kind in ForgeKind::ALL {
        let path = dir.join("skills").join(kind.name()).join("SKILL.md");
        write_creating_parent(&path, skill(kind))?;
    }
    Ok(())
}

fn write_creating_parent(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().expect("installed paths have parents");
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;
    std::fs::write(path, contents).with_context(|| format!("failed to write {}", path.display()))
}

/// Merge the codegraph MCP server into opencode's config, giving the agent
/// the `codegraph_explore` tool; everything else in the file is preserved.
/// Without codegraph the config is left alone, since it is often mounted
/// read-only; a leftover entry is reported instead of removed, because
/// opencode would try to spawn a binary that isn't there.
pub fn install_mcp(dir: &Path, codegraph: bool) -> Result<()> {
    let path = opencode_json(dir);
    if !codegraph {
        if configures_codegraph(&path) {
            tracing::warn!(
                "{} still configures the codegraph MCP server; remove the entry by hand",
                path.display()
            );
        }
        return Ok(());
    }
    edit_json(&path, |config| {
        config["mcp"]["codegraph"] = serde_json::json!({
            "type": "local",
            "command": ["codegraph", "serve", "--mcp"],
            "enabled": true,
        });
    })
}

/// Hand the opencode plugin install to rtk itself: `rtk init -g --opencode`
/// writes `~/.config/opencode/plugins/rtk.ts` and nothing else, only when the
/// contents changed, so repeating it every startup costs nothing. The plugin
/// pipes each shell command the agent runs through `rtk rewrite`, swapping in
/// the rtk equivalent so the agent reads compressed build and test output
/// instead of the raw firehose. Without rtk on the PATH there is nothing to
/// install and the agent reads raw output; a plugin left behind by an earlier
/// install disables itself when it can't find the binary. Nothing here is
/// allowed to fail startup, which is why it reports instead of returning.
pub fn install_rtk() {
    // `child::output` says "not found in PATH" for a missing rtk, and does
    // so under QEMU too, where the spawn alone can't tell.
    if let Err(err) = crate::child::output(Command::new("rtk").args(["init", "-g", "--opencode"]))
    {
        tracing::warn!("{err:#}; the agent's commands run unrewritten");
        return;
    }
    if let Err(err) = install_rtk_config(&rtk_config_path()) {
        tracing::warn!("{err:#}");
    }
}

/// rtk's config, written only when the deployment hasn't supplied one — it is
/// rtk's file, not ours. `gh` and `glab` are kept out of the rewrite because
/// the forge skills have the agent read review comments and notification
/// thread ids straight out of those commands' output, and rtk compresses
/// exactly that away. `grep`, `diff` and `pytest` are kept out because rtk
/// does not just compress their output, it changes what they answer: the
/// turn logs show `grep -v` reporting the lines it was told to leave out, a
/// `\|` alternation counted as matches across files that have none, and a
/// `pytest` that isn't installed summarized as "No tests collected" — each
/// of which the agent acted on. The savings rtk is here for are in build and
/// test output, which these don't touch.
const RTK_CONFIG: &str = "\
# Written by codemine because no rtk config was present; edit freely.
[hooks]
exclude_commands = [\"gh\", \"glab\", \"grep\", \"diff\", \"pytest\"]
";

/// Where rtk reads its config, resolved the way rtk resolves it: its
/// `dirs::config_dir` honors `XDG_CONFIG_HOME` exactly as `xdg_dir` does.
pub fn rtk_config_path() -> PathBuf {
    crate::config::xdg_dir("XDG_CONFIG_HOME", ".config").join("rtk/config.toml")
}

/// Write the config if there isn't one, leaving an operator's own settings
/// alone. The path is a parameter rather than read from the environment so the
/// test can point it at a tempdir without touching env the rest of the suite
/// shares.
fn install_rtk_config(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    write_creating_parent(path, RTK_CONFIG.as_bytes())
}

/// Stands in for the client key when none is configured. A CLIProxyAPI with
/// an empty `api-keys` list — the default — accepts any key, but the stock
/// providers refuse to send a request without one, so the field can't just
/// be left out.
const UNUSED_API_KEY: &str = "cliproxyapi";

/// Point each of opencode's stock providers in [`crate::proxy::ROUTES`] at
/// CLIProxyAPI: base URL and client key merged into `opencode.json`,
/// everything else preserved. The proxy speaks each vendor's own API shape,
/// so the stock providers work against it with no auth.json entry and no
/// plugin. The file is written owner-only since it carries the key — see
/// [`edit_json`].
pub fn install_provider(dir: &Path, proxy: &crate::settings::ProxySettings) -> Result<()> {
    let api_key = if proxy.api_key.is_empty() {
        UNUSED_API_KEY
    } else {
        &proxy.api_key
    };
    edit_json(&opencode_json(dir), |config| {
        for route in &crate::proxy::ROUTES {
            config["provider"][route.provider]["options"] = serde_json::json!({
                // Each provider's default base URL ends in its API version
                // (https://api.anthropic.com/v1, .../v1beta for Gemini), so
                // the version segment belongs to the base URL.
                "baseURL": format!("{}{}", proxy.base_url, route.path),
                "apiKey": api_key,
            });
        }
    })
}

/// Whether opencode's config already names the codegraph MCP server. This is
/// the one arm that runs when the config may be untouchable, so an
/// unparseable file is treated as not configuring it rather than becoming a
/// startup failure.
fn configures_codegraph(path: &Path) -> bool {
    let config = read_json(path).unwrap_or_default();
    !config["mcp"]["codegraph"].is_null()
}

/// One task the runner can draw: the slug passed to the sweep prompt, plus
/// the instructions that slug selects, so the UI can explain a task without a
/// second copy of the text to keep in sync.
#[derive(Serialize)]
pub struct Task {
    pub slug: String,
    pub description: String,
    /// The section's markdown as the prompt carries it: no heading, no
    /// surrounding blank lines.
    #[serde(skip)]
    body: String,
}

/// The sweep command taken apart into the prose before its task sections,
/// the sections themselves, and the prose after them, so the user's own tasks
/// can be merged in and the whole put back together for the prompt.
struct Sweep {
    preamble: String,
    tasks: Vec<Task>,
    trailer: String,
    /// The command as the prompt sends it, the merged task sections included.
    rendered: String,
}

/// The file in the workspace the user's own tasks are read from, in the same
/// `## "slug"` sections the sweep command uses.
pub const CUSTOM_TASKS: &str = "tasks.md";

static SWEEP_POOL: OnceLock<Sweep> = OnceLock::new();

/// The sweep command with the user's tasks merged in, parsed once per
/// process: the draw asks after a task's instructions for every candidate it
/// weighs. Without [`load_custom_tasks`] having run first it is the built-in
/// command alone.
fn sweep() -> &'static Sweep {
    SWEEP_POOL.get_or_init(|| merge(builtin(), "").expect("sweep.md merges with nothing"))
}

/// The built-in command taken apart. It is compiled in, so failing to parse
/// it is a defect in the binary and not a condition to report.
fn builtin() -> Sweep {
    let source = str::from_utf8(SWEEP).expect("sweep.md is UTF-8");
    parse_sweep(source).expect("sweep.md parses")
}

/// Read the user's own tasks from `path`, if the file is there, and merge
/// them into the pool for the rest of the process. A section whose slug the
/// sweep command already defines appends its lines to that task's
/// instructions; any other slug is a new task. Has to run before anything
/// reads the pool, since the pool is fixed once read.
///
/// A file that is there but unreadable or malformed fails startup rather
/// than being dropped: the user wrote it to have those tasks run, and
/// sweeping without them is not what they asked for.
pub fn load_custom_tasks(path: &Path) -> Result<()> {
    let custom = match std::fs::read_to_string(path) {
        Ok(custom) => custom,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("failed to read {}", path.display())),
    };
    let pool = merge(builtin(), &custom)
        .with_context(|| format!("{} is not a valid task file", path.display()))?;
    SWEEP_POOL
        .set(pool)
        .map_err(|_| anyhow::anyhow!("custom tasks loaded after the task pool was read"))
}

/// The task pool: the sweep command's `## "slug"` sections, with the user's
/// own merged in.
pub fn tasks() -> &'static [Task] {
    &sweep().tasks
}

/// Split a sweep command into prose, task sections and prose. The task
/// sections are the run of `## "slug"` headings; the first other heading
/// after them starts the trailer, and everything from there on is kept as it
/// is.
fn parse_sweep(source: &str) -> Result<Sweep> {
    let mut preamble = String::new();
    let mut sections: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut trailer = String::new();
    for line in source.split_inclusive('\n') {
        if !trailer.is_empty() {
            trailer.push_str(line);
        } else if let Some(slug) = section_slug(line) {
            sections.push((slug, Vec::new()));
        } else if let Some((_, lines)) = sections.last_mut() {
            if line.starts_with('#') {
                // Any other heading ends the run of task sections.
                trailer.push_str(line);
            } else {
                lines.push(line);
            }
        } else {
            preamble.push_str(line);
        }
    }
    let tasks = sections
        .into_iter()
        .map(|(slug, lines)| section(slug, &lines))
        .collect();
    Ok(Sweep {
        preamble,
        tasks,
        trailer,
        rendered: String::new(),
    })
}

/// The slug a `## "slug"` heading line names.
fn section_slug(line: &str) -> Option<&str> {
    line.trim_end()
        .strip_prefix("## \"")
        .and_then(|s| s.strip_suffix('"'))
}

/// One task section's lines as a task, kept as its body. A
/// `<!-- trigger: … -->` line, which said what gave the task a turn before
/// the chooser picked every turn, is dropped with a warning: it is for the
/// runner and not the agent, and the runner no longer reads it. What the
/// task's prose says is what the chooser goes by.
fn section(slug: &str, lines: &[&str]) -> Task {
    let mut body = Vec::new();
    for line in lines {
        if let Some(name) = directive(line, "trigger") {
            tracing::warn!(
                "task \"{slug}\": trigger lines are no longer read; dropping \"{name}\" \
                 (say how often the task is worth a turn in its instructions instead)"
            );
        } else {
            body.push(line.trim_end_matches(['\n', '\r']));
        }
    }
    let body = body.join("\n").trim_matches('\n').to_owned();
    Task {
        slug: slug.to_owned(),
        description: describe(&body),
        body,
    }
}

/// The value a `<!-- key: value -->` line gives `key`.
fn directive<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.trim()
        .strip_prefix("<!--")?
        .strip_suffix("-->")?
        .trim()
        .strip_prefix(key)?
        .strip_prefix(':')
        .map(str::trim)
}

/// The built-in command with the user's task file merged in, and rendered
/// back out for the prompt. A custom section for a slug the command defines
/// appends to its instructions; a section for any other slug is a new task,
/// after the built-in ones. Anything in the file outside a task section is ignored.
fn merge(mut sweep: Sweep, custom: &str) -> Result<Sweep> {
    for task in parse_sweep(custom)?.tasks {
        if let Some(existing) = sweep.tasks.iter_mut().find(|t| t.slug == task.slug) {
            if !task.body.is_empty() {
                if !existing.body.is_empty() {
                    existing.body.push('\n');
                }
                existing.body.push_str(&task.body);
                existing.description = describe(&existing.body);
            }
        } else {
            validate_slug(&task.slug)?;
            sweep.tasks.push(task);
        }
    }
    let mut rendered = sweep.preamble.clone();
    for task in &sweep.tasks {
        rendered.push_str(&format!("## \"{}\"\n\n{}\n\n", task.slug, task.body));
    }
    rendered.push_str(&sweep.trailer);
    sweep.rendered = rendered;
    Ok(sweep)
}

/// A new task's slug has to work everywhere a built-in one does: as a word
/// in the prompt, a label in the UI, a key in config.json, and a part of the
/// draw ledger's colon-separated keys.
fn validate_slug(slug: &str) -> Result<()> {
    if slug.is_empty()
        || !slug
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!("task slug \"{slug}\" may only contain ASCII letters, digits, '-' and '_'");
    }
    Ok(())
}

/// A task section's markdown bullets as tooltip text: one line per bullet,
/// with the soft-wrapped continuation lines joined back up.
fn describe(body: &str) -> String {
    let mut bullets: Vec<String> = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match trimmed.strip_prefix("- ") {
            Some(text) => {
                let indent = &line[..line.len() - line.trim_start().len()];
                bullets.push(format!("{indent}- {text}"));
            }
            None => match bullets.last_mut() {
                Some(bullet) => {
                    bullet.push(' ');
                    bullet.push_str(trimmed);
                }
                None => bullets.push(trimmed.to_owned()),
            },
        }
    }
    bullets.join("\n")
}

/// The task the sweep command defines under this slug, if any.
pub fn task(slug: &str) -> Option<&'static Task> {
    tasks().iter().find(|task| task.slug == slug)
}

/// Whether the sweep command defines this task. A stored slug it doesn't
/// define — a task that has since been removed, or a typo in a hand-edited
/// config.json — carries no instructions, so drawing it would spend a whole
/// agent session on a bare word.
pub fn defines(slug: &str) -> bool {
    task(slug).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tasks_carry_their_sweep_instructions() {
        let by_slug = |slug: &str| {
            task(slug)
                .unwrap_or_else(|| panic!("no {slug} task"))
                .description
                .as_str()
        };

        // Wrapped lines are joined back into one bullet per instruction.
        assert_eq!(
            by_slug("todo"),
            "- Handle a TODO comment in the code or a TODO list item from the \
             project's AGENTS.md"
        );
        assert_eq!(by_slug("respond").lines().count(), 4);
        // Nested bullets keep their indentation.
        assert!(
            by_slug("bump").contains("\n  - Only make a PR"),
            "{}",
            by_slug("bump")
        );
        // The `# General information` section is not a task and its prose
        // never lands on the task above it.
        assert!(!tasks().iter().any(|task| task.slug.starts_with('#')));
        assert!(
            !by_slug("roleplay").contains("nix"),
            "{}",
            by_slug("roleplay")
        );
    }

    /// Taking the command apart and putting it back together changes
    /// nothing, and it carries no trigger line for the runner to warn about.
    #[test]
    fn the_builtin_command_renders_as_written() {
        let source = str::from_utf8(SWEEP).unwrap();
        assert!(
            !source
                .lines()
                .any(|line| directive(line, "trigger").is_some()),
            "sweep.md still declares a trigger"
        );
        assert_eq!(sweep().rendered, source);
        assert!(sweep().trailer.starts_with("# General information"));
    }

    fn merged(custom: &str) -> Result<Sweep> {
        merge(builtin(), custom)
    }

    #[test]
    fn a_custom_section_for_a_builtin_task_appends_to_it() {
        let pool =
            merged("# My tasks\n\nprose nobody reads\n\n## \"todo\"\n\n- Also look in TODO.txt\n")
                .unwrap();
        let todo = pool.tasks.iter().find(|t| t.slug == "todo").unwrap();
        assert_eq!(
            todo.description,
            format!("{}\n- Also look in TODO.txt", task("todo").unwrap().description)
        );
        assert!(
            pool.rendered.contains("AGENTS.md\n- Also look in TODO.txt\n\n## \"roleplay\""),
            "{}",
            pool.rendered
        );
        assert!(!pool.rendered.contains("prose nobody reads"));
        assert_eq!(pool.tasks.len(), tasks().len());
    }

    /// A trigger line left in a task file from before the chooser picked
    /// every turn is dropped, from the instructions and the prompt both,
    /// whatever it names, rather than failing startup.
    #[test]
    fn a_trigger_line_is_dropped() {
        let pool = merged(
            "## \"respond\"\n<!-- trigger: issue_comment -->\n\n\
             ## \"changelog\"\n<!-- trigger: hourly -->\n- Keep CHANGELOG.md\n",
        )
        .unwrap();
        let by_slug = |slug| pool.tasks.iter().find(|t| t.slug == slug).unwrap();
        assert_eq!(
            by_slug("respond").description,
            task("respond").unwrap().description
        );
        assert_eq!(by_slug("changelog").description, "- Keep CHANGELOG.md");
        assert!(!pool.rendered.contains("trigger"), "{}", pool.rendered);
    }

    #[test]
    fn a_custom_section_for_a_new_slug_is_a_new_task() {
        let pool = merged(
            "## \"changelog\"\n\n- Keep CHANGELOG.md in step \
             with the\n  merged PRs on $2\n\n## \"labels\"\n\n- Label new issues\n",
        )
        .unwrap();
        let slugs: Vec<&str> = pool.tasks.iter().map(|t| t.slug.as_str()).collect();
        assert_eq!(&slugs[slugs.len() - 2..], ["changelog", "labels"]);
        let changelog = &pool.tasks[slugs.len() - 2];
        assert_eq!(
            changelog.description,
            "- Keep CHANGELOG.md in step with the merged PRs on $2"
        );
        // New sections land after the built-in ones and before the trailer.
        assert!(
            pool.rendered.contains(
                "## \"changelog\"\n\n- Keep CHANGELOG.md in step with the\n  merged PRs on \
                 $2\n\n## \"labels\"\n\n- Label new issues\n\n# General information"
            ),
            "{}",
            pool.rendered
        );
    }

    #[test]
    fn a_malformed_task_file_is_refused() {
        for slug in ["a:b", "two words", ""] {
            assert!(merged(&format!("## \"{slug}\"\n- y\n")).is_err(), "{slug}");
        }
    }

    #[test]
    fn a_missing_task_file_is_no_custom_tasks() {
        let dir = tempfile::tempdir().unwrap();
        load_custom_tasks(&dir.path().join(CUSTOM_TASKS)).unwrap();
    }

    #[test]
    fn install_writes_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        install(dir.path()).unwrap();
        for (path, kind) in [
            ("skills/gitea/SKILL.md", ForgeKind::Gitea),
            ("skills/github/SKILL.md", ForgeKind::Github),
            ("skills/gitlab/SKILL.md", ForgeKind::Gitlab),
        ] {
            assert_eq!(std::fs::read(dir.path().join(path)).unwrap(), skill(kind));
        }

        let stale = dir.path().join("skills/github/SKILL.md");
        std::fs::write(&stale, "stale").unwrap();
        install(dir.path()).unwrap();
        assert_eq!(std::fs::read(&stale).unwrap(), skill(ForgeKind::Github));
        // The sweep prompt is sent with each turn, not installed as a command.
        assert!(!dir.path().join("commands").exists());
    }

    /// The GitLab skill's commands have to be ones `glab` actually runs as
    /// written. `glab api` has no `--jq`, and it sends a bracketed field name
    /// such as `-f "position[new_line]=42"` as a literal JSON key, which
    /// GitLab ignores. A review built that way lands as one plain comment
    /// with no line anchors.
    #[test]
    fn gitlab_skill_commands_are_ones_glab_runs() {
        let skill = std::str::from_utf8(skill(ForgeKind::Gitlab)).unwrap();
        let commands = skill
            .lines()
            .filter(|line| line.trim_start().starts_with("glab "));
        for line in commands {
            assert!(!line.contains("--jq"), "glab has no --jq: {line}");
        }
        let tokens: Vec<&str> = skill.split_whitespace().collect();
        for pair in tokens.windows(2) {
            if ["-f", "-F", "--field", "--raw-field"].contains(&pair[0]) {
                let name = pair[1].trim_matches(['"', '\'']);
                let name = name.split('=').next().unwrap_or(name);
                assert!(!name.contains('['), "bracketed glab field: {}", pair[1]);
            }
        }

        // Findings go out as anchored drafts, published by the verdict.
        let review = skill
            .split("## Reviewing a merge request")
            .nth(1)
            .and_then(|rest| rest.split("\n## ").next())
            .expect("the gitlab skill has a review section");
        for needle in [
            "draft_notes",
            "--input",
            "Content-Type: application/json",
            "old_line",
            "new_line",
            "/submit_review",
        ] {
            assert!(
                review.contains(needle),
                "{needle} missing from the review section"
            );
        }
    }

    #[test]
    fn sweep_prompt_fills_in_the_turn() {
        let prompt = sweep_prompt(
            &Assignment {
                task: "rebase",
                repo: "cilki/$2-repo",
                forge: "gitea",
                dir: Path::new("/work/some dir/repo"),
                notes: Path::new("/work/notes/gitea/cilki/$2-repo/rebase.md"),
                others: &["docs", "investor"],
                repos: &["cilki/lib", "cilki/$4-site"],
                scratch: Path::new("/work/scratch/12"),
                notes_dir: Path::new("/work/notes"),
                threads: &[],
            },
            true,
            None,
        );
        // No front matter: opencode would take it as part of the message.
        assert!(
            prompt.starts_with("You are an assistant developer."),
            "{prompt}"
        );
        assert!(!prompt.contains("description:"));
        assert!(prompt.contains("Your assigned task for this turn: rebase\n"));
        // A value holding a placeholder goes in as it is.
        assert!(
            prompt.contains("Your assigned repository: cilki/$2-repo, hosted on our gitea forge")
        );
        assert!(prompt.contains("checked out on its\ndefault branch at `/work/some dir/repo`"));
        assert!(prompt.contains("Load the `gitea` skill"));
        assert!(prompt.contains("as the\n  `gitea` skill describes"));
        assert!(prompt.contains(
            "- `/work/notes/gitea/cilki/$2-repo/rebase.md`, this task's own on this repository"
        ));
        assert!(prompt.contains("enabled on this repository: `docs`, `investor`."));
        assert!(prompt.contains("and no others: `cilki/lib`, `cilki/$4-site`.\n"));
        assert!(prompt.contains("Clone the one you need to `/work/scratch/12/<owner>/<repo>`"));
        // The shared notes are spelled out where the runner prepares and
        // caps them.
        let work = Path::new("/work");
        for shared in [
            crate::workspace::repo_notes_path(work, "gitea", "cilki/$2-repo"),
            crate::workspace::runner_notes_path(work),
        ] {
            let shared = format!("`{}`", shared.display());
            assert!(prompt.contains(&shared), "{shared} not in {prompt}");
        }
        for placeholder in ["$1", "$3", "$5", "$6", "$7", "$8", "$9"] {
            assert!(
                !prompt.contains(placeholder),
                "{placeholder} left in the prompt"
            );
        }
        // Everything after the front matter survives, task sections included.
        assert!(prompt.contains("## \"rebase\""));
        assert!(prompt.ends_with("rediscovering this.\n"));
    }

    /// A `respond` turn is told which other ticked tasks it may take on:
    /// never itself, never the tasks the forge's activity queues turns of
    /// their own for, never one the repository hasn't ticked, and `none`
    /// when that leaves nothing, so the sentence still reads.
    #[test]
    fn a_turn_is_offered_the_other_ticked_tasks_that_wait_for_the_draw() {
        let ticked = ["respond", "review", "rebase", "docs", "nope"];
        let others = other_tasks("respond", |slug| ticked.contains(&slug));
        assert_eq!(others, ["rebase", "docs"]);
        assert!(other_tasks("respond", |slug| ["respond", "review"].contains(&slug)).is_empty());

        let prompt = sweep_prompt(
            &Assignment {
                task: "respond",
                repo: "me/repo",
                forge: "gitea",
                dir: Path::new("/r"),
                notes: Path::new("/n/respond.md"),
                others: &[],
                repos: &[],
                scratch: Path::new("/s"),
                notes_dir: Path::new("/work/notes"),
                threads: &[],
            },
            true,
            None,
        );
        assert!(
            prompt.contains("enabled on this repository: none."),
            "{prompt}"
        );
    }

    /// A turn picked for notification threads is told which, after the
    /// rest of the prompt, with what each is about where the feed said.
    #[test]
    fn sweep_prompt_lists_the_threads_the_turn_was_picked_for() {
        use crate::events::{Subject, Thread};
        let threads = [
            Thread {
                id: "55".into(),
                stamp: "t1".into(),
                subject: Subject::Pr,
                number: Some(12),
                title: "Fix $1".into(),
            },
            Thread {
                id: "56".into(),
                stamp: "t1".into(),
                subject: Subject::Issue,
                number: None,
                title: String::new(),
            },
        ];
        let assignment = |threads| Assignment {
            task: "respond",
            repo: "me/repo",
            forge: "gitea",
            dir: Path::new("/r"),
            notes: Path::new("/n/respond.md"),
            others: &[],
            repos: &[],
            scratch: Path::new("/s"),
            notes_dir: Path::new("/work/notes"),
            threads,
        };
        let plain = sweep_prompt(&assignment(&[]), true, None);
        assert!(!plain.contains("# Notifications"));
        let picked = sweep_prompt(&assignment(&threads), true, None);
        let section = picked.strip_prefix(plain.as_str()).expect("appended");
        assert!(section.starts_with("\n# Notifications\n"), "{section}");
        assert!(
            section.ends_with("- thread 55: PR #12 \"Fix $1\"\n- thread 56: issue\n"),
            "{section}"
        );
    }

    /// A turn a forge comment asked for ends on that comment, quoted as it
    /// was written — placeholders included, which are not expanded.
    #[test]
    fn sweep_prompt_quotes_the_comment_that_asked_for_the_turn() {
        let focus = crate::events::Focus {
            author: "cilki".into(),
            url: "https://git.example.com/cilki/repo/issues/3#issuecomment-9".into(),
            text: "the README says $1\n\nand port 3000".into(),
        };
        let notes = Path::new("/n/docs.md");
        let plain = sweep_prompt(
            &Assignment {
                task: "docs",
                repo: "me/repo",
                forge: "gitea",
                dir: Path::new("/r"),
                notes,
                others: &[],
                repos: &[],
                scratch: Path::new("/s"),
                notes_dir: Path::new("/work/notes"),
                threads: &[],
            },
            true,
            None,
        );
        let asked = sweep_prompt(
            &Assignment {
                task: "docs",
                repo: "me/repo",
                forge: "gitea",
                dir: Path::new("/r"),
                notes,
                others: &[],
                repos: &[],
                scratch: Path::new("/s"),
                notes_dir: Path::new("/work/notes"),
                threads: &[],
            },
            true,
            Some(&focus),
        );
        let section = asked.strip_prefix(plain.as_str()).expect("appended");
        assert!(section.contains(
            "@cilki asked for this turn in https://git.example.com/cilki/repo/issues/3#issuecomment-9."
        ));
        assert!(section.contains("> the README says $1\n>\n> and port 3000\n"));
        assert!(section.contains("rather than choosing your own target"));

        let bare = crate::events::Focus {
            text: String::new(),
            ..focus
        };
        let asked = sweep_prompt(
            &Assignment {
                task: "docs",
                repo: "me/repo",
                forge: "gitea",
                dir: Path::new("/r"),
                notes,
                others: &[],
                repos: &[],
                scratch: Path::new("/s"),
                notes_dir: Path::new("/work/notes"),
                threads: &[],
            },
            true,
            Some(&bare),
        );
        assert!(asked.contains("no further detail"));
        assert!(!asked.contains("\n> "));
    }

    /// The codegraph paragraph is in the prompt exactly when the tool is:
    /// recommending `codegraph_explore` to a session that has no such tool
    /// is a paragraph the agent has to read past. The markers themselves
    /// never reach the agent, and dropping the block leaves no double blank
    /// line behind.
    #[test]
    fn sweep_prompt_recommends_codegraph_only_when_it_is_there() {
        let notes = Path::new("/n/docs.md");
        let with = sweep_prompt(
            &Assignment {
                task: "docs",
                repo: "me/repo",
                forge: "gitea",
                dir: Path::new("/r"),
                notes,
                others: &[],
                repos: &[],
                scratch: Path::new("/s"),
                notes_dir: Path::new("/work/notes"),
                threads: &[],
            },
            true,
            None,
        );
        let without = sweep_prompt(
            &Assignment {
                task: "docs",
                repo: "me/repo",
                forge: "gitea",
                dir: Path::new("/r"),
                notes,
                others: &[],
                repos: &[],
                scratch: Path::new("/s"),
                notes_dir: Path::new("/work/notes"),
                threads: &[],
            },
            false,
            None,
        );
        assert!(with.contains("Prefer the `codegraph_explore` tool"), "{with}");
        assert!(!without.contains("codegraph"), "{without}");
        for prompt in [&with, &without] {
            assert!(!prompt.contains("<!--"), "{prompt}");
            assert!(!prompt.contains("\n\n\n"), "{prompt}");
        }
        // Everything else is the same prompt.
        assert_eq!(
            with.replace(
                "Prefer the `codegraph_explore` tool over grep/find/broad file reads when\n\
                 exploring the codebase — it answers structural questions in a single call and is\n\
                 much cheaper. Fall back to normal exploration only if the tool is unavailable or\n\
                 fails.\n\n",
                ""
            ),
            without
        );
    }

    /// A turn is told about carrying a change into another repository only
    /// when there is one to carry it into: with the assigned repository the
    /// only one enabled, the paragraphs go whole, markers and all, and
    /// nothing else in the prompt moves.
    #[test]
    fn sweep_prompt_offers_other_repositories_only_when_there_are_some() {
        let prompt = |repos: &[&str]| {
            sweep_prompt(
                &Assignment {
                    task: "docs",
                    repo: "me/repo",
                    forge: "gitea",
                    dir: Path::new("/r"),
                    notes: Path::new("/n/docs.md"),
                    others: &[],
                    repos,
                    scratch: Path::new("/s/3"),
                    notes_dir: Path::new("/work/notes"),
                    threads: &[],
                },
                true,
                None,
            )
        };
        let (alone, among) = (prompt(&[]), prompt(&["me/lib"]));
        assert!(among.contains("and no others: `me/lib`."), "{among}");
        assert!(among.contains("`/s/3/<owner>/<repo>`"), "{among}");
        for gone in ["another of our repositories", "/s/3", "$7", "$8"] {
            assert!(!alone.contains(gone), "{gone} in:\n{alone}");
        }
        for prompt in [&alone, &among] {
            assert!(!prompt.contains("<!--"), "{prompt}");
            assert!(!prompt.contains("\n\n\n"), "{prompt}");
        }
        let (before, rest) = among
            .split_once("A change that cannot be made whole")
            .unwrap();
        let (_, after) = rest.split_once("the turn is still skipped.\n\n").unwrap();
        assert_eq!(format!("{before}{after}"), alone);
    }

    #[test]
    fn front_matter_is_only_a_leading_block() {
        assert_eq!(strip_front_matter("---\na: b\n---\n\nbody\n"), "body\n");
        assert_eq!(strip_front_matter("body\n---\nmore\n"), "body\n---\nmore\n");
        // An unterminated block is not front matter.
        assert_eq!(strip_front_matter("---\na: b\n"), "---\na: b\n");
    }

    #[test]
    fn install_mcp_merges_into_existing_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.json");

        install_mcp(dir.path(), true).unwrap();
        let config = read_json(&path).unwrap();
        assert_eq!(
            config["mcp"]["codegraph"]["command"],
            serde_json::json!(["codegraph", "serve", "--mcp"])
        );
        assert_eq!(config["mcp"]["codegraph"]["type"], "local");

        std::fs::write(
            &path,
            r#"{"theme":"dark","mcp":{"other":{"type":"remote","url":"http://x"}}}"#,
        )
        .unwrap();
        install_mcp(dir.path(), true).unwrap();
        let config = read_json(&path).unwrap();
        assert_eq!(config["theme"], "dark");
        assert_eq!(config["mcp"]["other"]["type"], "remote");
        assert_eq!(
            config["mcp"]["codegraph"]["enabled"],
            serde_json::json!(true)
        );
    }

    #[test]
    fn install_provider_merges_and_restricts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.json");
        let proxy = crate::settings::ProxySettings {
            api_key: "k1".into(),
            ..Default::default()
        };

        // No key configured: the provider is still wired to the proxy, with
        // the placeholder key a keyless proxy ignores.
        install_provider(
            dir.path(),
            &crate::settings::ProxySettings {
                api_key: String::new(),
                ..Default::default()
            },
        )
        .unwrap();
        let config = read_json(&path).unwrap();
        assert_eq!(
            config["provider"]["anthropic"]["options"]["apiKey"],
            UNUSED_API_KEY
        );

        install_provider(dir.path(), &proxy).unwrap();
        let config = read_json(&path).unwrap();
        // Every routed provider, each on its own API's version segment.
        for (provider, path) in [("anthropic", "/v1"), ("openai", "/v1"), ("google", "/v1beta")] {
            let options = &config["provider"][provider]["options"];
            assert_eq!(
                options["baseURL"],
                format!("{}{path}", crate::proxy::DEFAULT_BASE_URL),
                "{provider}"
            );
            assert_eq!(options["apiKey"], "k1", "{provider}");
        }
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");

        // An operator's own config arrives at whatever their umask allowed;
        // the key must not inherit that.
        std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        install_provider(dir.path(), &proxy).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");

        // A rewrite replaces the options wholesale (a changed key must not
        // leave the old one behind) but preserves the rest of the file.
        std::fs::write(
            &path,
            r#"{"theme":"dark","provider":{
                "anthropic":{"options":{"apiKey":"old","stale":true}},
                "openai":{"models":{"mine":{}},"options":{"apiKey":"old"}},
                "ollama":{"options":{"baseURL":"http://box:11434"}}
            }}"#,
        )
        .unwrap();
        install_provider(dir.path(), &proxy).unwrap();
        let config = read_json(&path).unwrap();
        assert_eq!(config["theme"], "dark");
        assert_eq!(config["provider"]["anthropic"]["options"]["apiKey"], "k1");
        assert!(config["provider"]["anthropic"]["options"]["stale"].is_null());
        // Only the options are the proxy's: the rest of a routed provider's
        // entry, and providers it doesn't route, are the operator's.
        assert_eq!(config["provider"]["openai"]["options"]["apiKey"], "k1");
        assert!(config["provider"]["openai"]["models"]["mine"].is_object());
        assert_eq!(
            config["provider"]["ollama"]["options"]["baseURL"],
            "http://box:11434"
        );
    }

    /// The file is shared with whatever else runs under the same $HOME — a
    /// turn on codemine's own repository starts the binary it built, and that
    /// instance's startup writes the default proxy into it. Reasserting the
    /// configured proxy has to take the file back to the settings while
    /// leaving the MCP entry.
    #[test]
    fn install_provider_takes_back_a_clobbered_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.json");
        let proxy = crate::settings::ProxySettings {
            base_url: "https://proxy.example:8317".into(),
            api_key: "k1".into(),
            ..Default::default()
        };
        install_mcp(dir.path(), true).unwrap();
        install_provider(dir.path(), &proxy).unwrap();

        // What a default-settings instance leaves behind.
        install_provider(dir.path(), &crate::settings::ProxySettings::default()).unwrap();
        let config = read_json(&path).unwrap();
        assert_eq!(
            config["provider"]["anthropic"]["options"]["baseURL"],
            format!("{}/v1", crate::proxy::DEFAULT_BASE_URL)
        );

        install_provider(dir.path(), &proxy).unwrap();
        let config = read_json(&path).unwrap();
        assert_eq!(
            config["provider"]["anthropic"]["options"]["baseURL"],
            "https://proxy.example:8317/v1"
        );
        assert_eq!(
            config["provider"]["google"]["options"]["baseURL"],
            "https://proxy.example:8317/v1beta"
        );
        assert_eq!(config["provider"]["anthropic"]["options"]["apiKey"], "k1");
        assert_eq!(config["mcp"]["codegraph"]["type"], "local");
    }

    #[test]
    fn install_mcp_leaves_config_alone_without_codegraph() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.json");

        // No config file: nothing created.
        install_mcp(dir.path(), false).unwrap();
        assert!(!path.exists());

        // An existing config is left byte-for-byte alone, entry or not, so a
        // read-only file can't fail the run.
        for original in [
            r#"{"theme":"dark"}"#,
            r#"{"mcp":{"codegraph":{"type":"local"}}}"#,
        ] {
            std::fs::write(&path, original).unwrap();
            install_mcp(dir.path(), false).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    /// A rename gives the file a new inode, so this tells a file that was
    /// rewritten with identical bytes from one that was never written at all.
    fn inode(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).unwrap().ino()
    }

    /// A config that already says everything codemine needs is left alone
    /// rather than rewritten. The arm that runs without codegraph refuses to
    /// touch the file at all on the grounds that it is often mounted
    /// read-only; the arms that maintain the entries used to rewrite exactly
    /// such a file on every startup and every settings save, which is a
    /// startup failure on a config nobody can write.
    #[test]
    fn an_unchanged_config_is_not_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = opencode_json(dir.path());
        let proxy = crate::settings::ProxySettings::default();

        install_mcp(dir.path(), true).unwrap();
        install_provider(dir.path(), &proxy).unwrap();
        let before = (std::fs::read(&path).unwrap(), inode(&path));

        install_mcp(dir.path(), true).unwrap();
        install_provider(dir.path(), &proxy).unwrap();
        assert_eq!((std::fs::read(&path).unwrap(), inode(&path)), before);

        // A real change still lands.
        install_provider(
            dir.path(),
            &crate::settings::ProxySettings {
                api_key: "k2".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(inode(&path), before.1);
    }

    /// Every write of the config is owner-only, not just the one that
    /// happens to carry the client key: `install_mcp` runs first and creates
    /// the file, and the key lands in it moments later.
    #[test]
    fn the_config_is_owner_only_whichever_write_created_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        install_mcp(dir.path(), true).unwrap();
        let mode = std::fs::metadata(opencode_json(dir.path()))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");
    }

    /// An empty config is what a `touch` or an interrupted write leaves, and
    /// there is nothing in it to preserve — reading it as an empty object
    /// beats failing startup over it. A file with something in it that isn't
    /// JSON is a different thing: somebody wrote that, and the alternative
    /// to an error is replacing their typo.
    #[test]
    fn an_empty_config_is_not_a_malformed_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = opencode_json(dir.path());
        let proxy = crate::settings::ProxySettings::default();

        std::fs::write(&path, "\n  \n").unwrap();
        install_provider(dir.path(), &proxy).unwrap();
        install_mcp(dir.path(), true).unwrap();
        let config = read_json(&path).unwrap();
        assert_eq!(
            config["provider"]["anthropic"]["options"]["baseURL"],
            format!("{}/v1", crate::proxy::DEFAULT_BASE_URL)
        );
        assert_eq!(config["mcp"]["codegraph"]["type"], "local");

        std::fs::write(&path, "{ not json").unwrap();
        let err = install_provider(dir.path(), &proxy).unwrap_err();
        assert!(format!("{err:#}").contains("is not valid JSON"), "{err:#}");
        assert!(install_mcp(dir.path(), true).is_err());
        // Left exactly as it was found, rather than replaced.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    /// rtk's own config is ours to create but not to own: the exclusions land
    /// when there is nothing there, and an operator's file survives untouched.
    #[test]
    fn install_rtk_config_only_writes_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rtk/config.toml");

        install_rtk_config(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains(r#"exclude_commands = ["gh", "glab", "grep", "diff", "pytest"]"#));

        let original = "[hooks]\nexclude_commands = [\"curl\"]\n";
        std::fs::write(&path, original).unwrap();
        install_rtk_config(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}
