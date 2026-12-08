//! The guard: a Claude Code `PreToolUse` hook (and a git `pre-push` hook)
//! that keeps every Claude session in this repository, agents and people
//! alike, off the shared branches, away from merging, and out of the game's
//! and the cache's folders.
//!
//! It prevents accidents; it is not a security boundary. A shell running as
//! the same Windows user can undo anything local. What protects the shared
//! branches is GitHub's rulesets and an account for agents without admin
//! rights (CLAUDE.md, "The guard").

use std::path::{Path, PathBuf};

use super::station::Station;

/// Branches no session writes to: exact names, then prefixes. Compared
/// case-insensitively (refs on NTFS are case-insensitive).
pub const PROTECTED: &[&str] = &["main", "staging", "agents/next", "perf/buffer-pools"];
pub const PROTECTED_PREFIXES: &[&str] = &["sam_", "damian_"];

/// What only people change, relative to the repository: the guard, what
/// builds and runs it (all of xtask, the root build files), and this PC's
/// station file. A trailing `/` is a folder.
pub const GUARD_PATHS: &[&str] = &[
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".cargo/",
    ".githooks/",
    "xtask/",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "scripts/agents/",
    "agent-runs/bin/",
    "station.toml",
];

/// The user's own Claude Code settings, relative to their home folder.
const HOME_SETTINGS: &[&str] = &[".claude/settings.json", ".claude/settings.local.json"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Block(String),
}

/// What a check needs to know about where it runs.
pub struct Ctx<'a> {
    /// A loop agent (run.ps1 starts those with `VICTORY_AGENT=1`, which their
    /// own commands cannot change): only then are [`GUARD_PATHS`] closed. A
    /// session a person supervises may build the automation itself.
    pub agent: bool,
    /// The loop agent's name (run.ps1 sets `VICTORY_AGENT_NAME`), if any.
    pub name: Option<&'a str>,
    /// The checked-out branch.
    pub current: &'a str,
    pub repo: &'a Path,
    pub game_dir: Option<&'a Path>,
    /// `%LOCALAPPDATA%`; the cache is its `larp` folder.
    pub appdata: Option<&'a Path>,
    pub home: Option<&'a Path>,
}

/// Whether a branch name (`main`, `refs/heads/main`, `heads/main`) is
/// protected.
pub fn is_protected(branch: &str) -> bool {
    let b = branch.trim().to_ascii_lowercase();
    let b = b
        .strip_prefix("refs/heads/")
        .or_else(|| b.strip_prefix("heads/"))
        .unwrap_or(&b);
    PROTECTED.contains(&b) || PROTECTED_PREFIXES.iter().any(|p| b.starts_with(p))
}

/// Whether `branch` (maybe `refs/heads/…`) is an agent branch:
/// `<type>/<issue>-<slug>`, e.g. `fix/12-tile-slack`.
pub fn is_agent_branch(branch: &str) -> bool {
    let b = branch.trim();
    let b = b.strip_prefix("refs/heads/").unwrap_or(b);
    let Some((kind, tail)) = b.split_once('/') else {
        return false;
    };
    let Some((issue, slug)) = tail.split_once('-') else {
        return false;
    };
    crate::conventional::TYPES.contains(&kind)
        && !issue.is_empty()
        && issue.bytes().all(|c| c.is_ascii_digit())
        && !slug.is_empty()
        && slug
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// The start point an agent branch is made from.
pub const AGENT_START: &str = "origin/agents/next";

fn block(why: impl Into<String>) -> Verdict {
    Verdict::Block(format!("{} (see CLAUDE.md, \"The guard\")", why.into()))
}

/// [`check_command`] with only the current branch known.
#[cfg(test)]
pub fn check_command_on(cmd: &str, current: &str) -> Verdict {
    check_command(
        cmd,
        &Ctx {
            agent: true,
            name: None,
            current,
            repo: Path::new("."),
            game_dir: None,
            appdata: None,
            home: None,
        },
    )
}

/// Checks a Bash or PowerShell command.
pub fn check_command(cmd: &str, ctx: &Ctx) -> Verdict {
    let v = backstops(cmd, ctx);
    if v != Verdict::Allow {
        return v;
    }
    let mut current = ctx.current.to_string();
    for part in split_commands(cmd) {
        let tokens = tokenize(&part);
        // `GH_REPO=larpcity/larp gh …` points every gh call there.
        if tokens.iter().any(|t| {
            let t = t.to_ascii_lowercase();
            t.starts_with("gh_repo=") && t.contains(UPSTREAM)
        }) || part.to_ascii_lowercase().contains("$env:gh_repo")
            && part.to_ascii_lowercase().contains(UPSTREAM)
        {
            return block(format!(
                "GH_REPO stays on the fork; {UPSTREAM} is only read, with `-R {UPSTREAM}`"
            ));
        }
        if is_gh_graphql(&tokens) && expands_shell(&part) {
            return block(
                "`gh api graphql` with a shell variable or command in it cannot be checked; write the document out in single quotes",
            );
        }
        let v = check_simple(&tokens, &current, ctx);
        if v != Verdict::Allow {
            return v;
        }
        // A later part runs on the branch an earlier one switched to.
        if let Some(b) = switched_to(&tokens) {
            current = b;
        }
    }
    Verdict::Allow
}

/// Checks on the command's whole text, for what a parser misses: a push
/// naming a protected branch, and shell writes to guarded places.
fn backstops(cmd: &str, ctx: &Ctx) -> Verdict {
    let flat: String = cmd
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !matches!(c, '"' | '\'' | '`' | '\\'))
        .collect();
    let words: Vec<&str> = flat
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '.' | '-')))
        .filter(|w| !w.is_empty())
        .collect();
    if flat.contains("git") && words.contains(&"push") && words.iter().any(|w| is_protected(w)) {
        return block("a `git push` that names a protected branch");
    }
    split_commands(cmd)
        .iter()
        .map(|part| shell_write(&without_gh_bodies(part), ctx))
        .find(|v| *v != Verdict::Allow)
        .unwrap_or(Verdict::Allow)
}

/// Agents whose only file writes are `agent-runs/<agent>-*.md` (long
/// comment bodies for `gh --body-file`).
const SCRATCH_WRITERS: &[&str] = &["planner", "triage", "reviewer", "analyst"];

/// A gh comment or body command with its body text taken out. A body is
/// data posted to GitHub, so the paths it names are not writes; the marker
/// checks still read it. A part whose quotes let the shell expand something
/// (`$`, a backtick outside single quotes) is left whole: the body could run
/// a command.
fn without_gh_bodies(part: &str) -> String {
    // A redirect or pipe can fuse with a body token (`--body=x>f`), so any
    // part that has one is checked whole.
    // A backslash may escape a quote, which the scans here do not follow, so
    // such a part (or one with unbalanced quotes) is checked whole too.
    if expands_shell(part)
        || has_unquoted_redirect(part)
        || part.contains('\\')
        || !quotes_balanced(part)
    {
        return part.to_string();
    }
    let toks = command_tokens(&tokenize(part));
    if toks.first().is_none_or(|t| program(t) != "gh") {
        return part.to_string();
    }
    let args = &toks[1..];
    let words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| !a.starts_with('-'))
        .collect();
    let is_api = words.first() == Some(&"api");
    let has_body = matches!(
        words.as_slice(),
        ["issue", "comment" | "create" | "edit", ..]
            | ["pr", "comment" | "create" | "edit" | "review", ..]
            | ["api", ..]
    );
    if !has_body {
        return part.to_string();
    }
    let is_body = |v: &str| v.starts_with("body=");
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        i += 1;
        if is_api {
            let field = matches!(a.as_str(), "-f" | "--raw-field" | "-F" | "--field");
            if field
                && args
                    .get(i)
                    .is_some_and(|v| is_body(v) && !v.starts_with('-'))
            {
                i += 1;
                continue;
            }
            let glued = a
                .strip_prefix("--raw-field=")
                .or_else(|| a.strip_prefix("--field="))
                .or_else(|| {
                    a.strip_prefix("-f")
                        .or_else(|| a.strip_prefix("-F"))
                        .filter(|_| !a.starts_with("--"))
                });
            if glued.is_some_and(is_body) {
                continue;
            }
        } else if a == "--body" || a == "-b" {
            // Its value is the body (one that starts with `-` stays checked).
            if args.get(i).is_some_and(|v| !v.starts_with('-')) {
                i += 1;
            }
            continue;
        } else if a.starts_with("--body=")
            || (a.starts_with("-b") && !a.starts_with("--") && a.len() > 2)
        {
            continue;
        }
        out.push(a);
    }
    format!("gh {}", out.join(" "))
}

/// One command's write to a guarded place, if it is one.
fn shell_write(cmd: &str, ctx: &Ctx) -> Verdict {
    let mut path_text: String = cmd
        .to_ascii_lowercase()
        .replace('\\', "/")
        .chars()
        .filter(|c| !matches!(c, '"' | '\'' | '`'))
        .collect();
    // Redirects of output to a stream or to nothing are not writes.
    for r in [
        "2>&1",
        "1>&2",
        ">&2",
        ">&1",
        "2>/dev/null",
        ">/dev/null",
        "> /dev/null",
        ">$null",
        "> $null",
    ] {
        path_text = path_text.replace(r, " ");
    }
    // The repository's own absolute paths read as repository-relative ones.
    let repo_text = ctx
        .repo
        .to_string_lossy()
        .to_ascii_lowercase()
        .replace('\\', "/");
    let repo_text = repo_text.trim_end_matches('/');
    if !repo_text.is_empty() && repo_text != "." {
        path_text = path_text.replace(&format!("{repo_text}/"), " ");
    }
    const WRITERS: &[&str] = &[
        "cp",
        "copy",
        "copy-item",
        "cpi",
        "mv",
        "move",
        "move-item",
        "mi",
        "rm",
        "del",
        "erase",
        "remove-item",
        "ri",
        "rmdir",
        "rd",
        "set-content",
        "sc",
        "add-content",
        "ac",
        "out-file",
        "new-item",
        "ni",
        "tee",
        "tee-object",
        "sed",
        "mklink",
        "ln",
        "rename",
        "ren",
        "rename-item",
        "rni",
        "truncate",
        "chmod",
        "attrib",
        "icacls",
        "mkdir",
        "md",
        "touch",
    ];
    let path_words: Vec<&str> = path_text
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')'))
        .collect();
    let writes = path_text.contains('>')
        || path_words
            .iter()
            .any(|w| WRITERS.contains(&w.rsplit('/').next().unwrap_or(w)));
    if !writes {
        return Verdict::Allow;
    }
    // Repository paths count only where a path starts (not `~/.cargo`).
    let starts_path = |text: &str, frag: &str| {
        text.match_indices(frag).any(|(i, _)| {
            let before = text[..i].chars().last();
            matches!(before, None | Some(' ' | '\t' | '=' | '>' | '(' | ','))
                || text[..i].ends_with(" ./")
                || text[..i].ends_with("=./")
        })
    };
    let mut repo_rel: Vec<String> = vec![".git/".into()];
    if ctx.agent {
        repo_rel.extend(
            GUARD_PATHS
                .iter()
                .map(|p| p.trim_end_matches('/').to_ascii_lowercase()),
        );
    }
    let as_text = |p: &Path| {
        p.to_string_lossy()
            .to_ascii_lowercase()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_string()
    };
    let mut absolute: Vec<String> = Vec::new();
    if let Some(g) = ctx.game_dir {
        absolute.push(as_text(g));
    }
    if let Some(a) = ctx.appdata {
        absolute.push(format!("{}/larp", as_text(a)));
    }
    if let Some(h) = ctx.home {
        absolute.extend(HOME_SETTINGS.iter().map(|s| format!("{}/{s}", as_text(h))));
    }
    let probe = format!(" {}", path_text.replace("./", " ./"));
    let hit = repo_rel
        .iter()
        .find(|g| starts_path(&probe, g) || starts_path(&probe, &format!("./{g}")))
        .or_else(|| {
            absolute
                .iter()
                .find(|g| !g.is_empty() && path_text.contains(g.as_str()))
        });
    match hit {
        Some(g) => block(format!(
            "a shell write that names `{g}`, which sessions do not change"
        )),
        None => Verdict::Allow,
    }
}

/// Whether the tokens are a `gh api graphql` call.
fn is_gh_graphql(tokens: &[String]) -> bool {
    let toks = command_tokens(tokens);
    toks.first().is_some_and(|t| program(t) == "gh")
        && toks.get(1).map(String::as_str) == Some("api")
        && toks[2..].iter().any(|t| t.eq_ignore_ascii_case("graphql"))
}

/// Whether a shell (bash or PowerShell) would expand something in `part`: a
/// `$` or `` ` `` outside single quotes.
fn expands_shell(part: &str) -> bool {
    let mut quote: Option<char> = None;
    for c in part.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            // A quote of the other kind is literal inside a quoted string.
            (Some('"'), '$' | '`') => return true,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '$' | '`') => return true,
            _ => {}
        }
    }
    false
}

/// Whether every quote in `part` is closed.
fn quotes_balanced(part: &str) -> bool {
    let mut quote: Option<char> = None;
    for c in part.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            _ => {}
        }
    }
    quote.is_none()
}

/// Whether `part` has a `>`, `<` or `|` outside quotes.
fn has_unquoted_redirect(part: &str) -> bool {
    let mut quote: Option<char> = None;
    for c in part.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '>' | '<' | '|') => return true,
            _ => {}
        }
    }
    false
}

/// Splits on `;`, `&&`, `||`, `|`, `&` and newlines outside quotes.
fn split_commands(cmd: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => {
                quote = None;
                parts.last_mut().unwrap().push(c);
            }
            (Some(_), c) => parts.last_mut().unwrap().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                parts.last_mut().unwrap().push(c);
            }
            (None, ';' | '\n' | '\r') => parts.push(String::new()),
            (None, '&' | '|') => {
                if chars.peek() == Some(&c) {
                    chars.next();
                }
                parts.push(String::new());
            }
            (None, c) => parts.last_mut().unwrap().push(c),
        }
    }
    parts.into_iter().filter(|p| !p.trim().is_empty()).collect()
}

/// Splits on whitespace; quotes group and are removed. Backslashes are
/// literal (Windows paths).
fn tokenize(part: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for c in part.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                started = false;
            }
            (None, c) => cur.push(c),
        }
    }
    if started || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A program token's plain name: no folder, no `.exe`, lowercase.
fn program(token: &str) -> String {
    let name = token
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(token)
        .to_ascii_lowercase();
    name.strip_suffix(".exe")
        .map(str::to_string)
        .unwrap_or(name)
}

fn is_env_assignment(t: &str) -> bool {
    t.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty()
            && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !k.as_bytes()[0].is_ascii_digit()
    })
}

/// The tokens with grouping characters and leading wrappers taken off: the
/// program first.
fn command_tokens(tokens: &[String]) -> Vec<String> {
    let toks: Vec<String> = tokens
        .iter()
        .map(|t| {
            t.trim_start_matches(['(', '{'])
                .trim_end_matches([')', '}'])
                .to_string()
        })
        .filter(|t| !t.is_empty())
        .collect();
    let mut i = 0;
    while let Some(t) = toks.get(i) {
        let p = program(t);
        let wrapper = matches!(
            p.as_str(),
            "env"
                | "command"
                | "exec"
                | "time"
                | "nohup"
                | "sudo"
                | "then"
                | "do"
                | "else"
                | "if"
                | "while"
        );
        let assigns = t.starts_with('$') && toks.get(i + 1).map(String::as_str) == Some("=");
        if t == "&" || t == "!" || is_env_assignment(t) || wrapper {
            i += 1;
        } else if p == "timeout" || assigns {
            i += 2;
        } else {
            break;
        }
    }
    toks[i.min(toks.len())..].to_vec()
}

/// The global options of a git command skipped: the subcommand's index.
fn git_subcommand(args: &[String]) -> Result<usize, Verdict> {
    let mut i = 0;
    while let Some(a) = args.get(i) {
        match a.as_str() {
            "-c" | "--config-env" => {
                if let Some(v) = args.get(i + 1).filter(|v| risky_config(v)) {
                    return Err(block(format!(
                        "`git {a} {v}` changes how pushes, aliases or hooks work"
                    )));
                }
                i += 2;
            }
            "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--attr-source" => i += 2,
            a if a.starts_with("--config-env=") && risky_config(&a["--config-env=".len()..]) => {
                return Err(block(format!(
                    "`git {a}` changes how pushes, aliases or hooks work"
                )));
            }
            a if a.starts_with('-') => i += 1,
            _ => return Ok(i),
        }
    }
    Ok(i)
}

/// The branch a `git checkout <b>` / `git switch <b>` (or `-b`/`-c <b>`)
/// leaves checked out.
fn switched_to(tokens: &[String]) -> Option<String> {
    let toks = command_tokens(tokens);
    if toks.first().map(|t| program(t)).as_deref() != Some("git") {
        return None;
    }
    let args = &toks[1..];
    let sub = git_subcommand(args).ok()?;
    if !matches!(args.get(sub)?.as_str(), "checkout" | "switch") {
        return None;
    }
    let rest = &args[sub + 1..];
    if let Some(p) = rest
        .iter()
        .position(|a| matches!(a.as_str(), "-b" | "-B" | "-c" | "-C"))
    {
        return rest.get(p + 1).cloned();
    }
    let first = rest.iter().find(|a| !a.starts_with('-'))?;
    (!rest.iter().any(|a| a == "--")).then(|| first.clone())
}

fn check_simple(tokens: &[String], current: &str, ctx: &Ctx) -> Verdict {
    let toks = command_tokens(tokens);
    let Some(first) = toks.first() else {
        return Verdict::Allow;
    };
    let args = &toks[1..];
    if toks
        .windows(2)
        .any(|w| w[0] == "agents" && matches!(w[1].as_str(), "merge" | "bootstrap-repo"))
    {
        return block(
            "`agents merge` and `agents bootstrap-repo` run outside Claude sessions (run.ps1, an admin)",
        );
    }
    if ctx.agent {
        if let Some(sub) = toks.windows(2).find_map(|w| {
            (w[0] == "agents"
                && matches!(
                    w[1].as_str(),
                    "next" | "station-run" | "release" | "release-claim"
                ))
            .then(|| w[1].clone())
        }) {
            return block(format!(
                "`agents {sub}` is run.ps1's loop, not an agent's (it claims and labels work)"
            ));
        }
        if program(first) == "cargo" && args.iter().any(|a| a == "--fix" || a == "fix") {
            return block("`cargo fix` and `--fix` rewrite tracked files in the shared checkout");
        }
        if program(first) == "gh" {
            let v = check_marker_forgery(args, ctx.repo, ctx.name);
            if v != Verdict::Allow {
                return v;
            }
        }
    }
    let inner = |text: String| check_command(&text, &Ctx { current, ..*ctx });
    match program(first).as_str() {
        "git" => check_git(args, current, ctx.agent),
        "gh" => check_gh(args, ctx.agent),
        "bash" | "sh" | "zsh" => match args
            .iter()
            .position(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('c'))
        {
            Some(p) => args.get(p + 1).map_or(Verdict::Allow, |s| inner(s.clone())),
            None => Verdict::Allow,
        },
        "powershell" | "pwsh" => {
            let lower: Vec<String> = args.iter().map(|a| a.to_ascii_lowercase()).collect();
            if lower
                .iter()
                .any(|a| a.starts_with("-e") && "-encodedcommand".starts_with(a.as_str()))
            {
                return block("encoded PowerShell commands cannot be checked");
            }
            match lower
                .iter()
                .position(|a| a.len() >= 2 && "-command".starts_with(a.as_str()))
            {
                Some(p) => inner(args[p + 1..].join(" ")),
                None => Verdict::Allow,
            }
        }
        "cmd" => match args
            .iter()
            .position(|a| a.eq_ignore_ascii_case("/c") || a.eq_ignore_ascii_case("/k"))
        {
            Some(p) => inner(args[p + 1..].join(" ")),
            None => Verdict::Allow,
        },
        "iex" | "invoke-expression" => inner(args.join(" ")),
        "start-process" | "saps" | "start" => {
            let Some(target) = args.iter().find(|a| !a.starts_with('-')) else {
                return Verdict::Allow;
            };
            let list = args.iter().position(|a| {
                a.eq_ignore_ascii_case("-argumentlist") || a.eq_ignore_ascii_case("-args")
            });
            let rest: Vec<String> = list
                .map(|p| {
                    args[p + 1..]
                        .iter()
                        .flat_map(|a| a.split(','))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            inner(format!("{target} {}", rest.join(" ")))
        }
        _ => Verdict::Allow,
    }
}

/// Config keys that change what a push targets, add aliases or move hooks.
fn risky_config(key_or_kv: &str) -> bool {
    let k = key_or_kv
        .split('=')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    ["alias.", "remote.", "push.", "branch.", "url."]
        .iter()
        .any(|p| k.starts_with(p))
        || k == "core.hookspath"
}

/// An agent's `git checkout` / `git switch`: to a new agent branch from
/// [`AGENT_START`], to an existing agent branch, or (checkout) files after
/// `--`. Anything else could leave a tree without the guard checked out.
fn check_agent_switch(sub_name: &str, rest: &[String]) -> Verdict {
    if sub_name == "checkout" && rest.iter().any(|a| a == "--") {
        return Verdict::Allow;
    }
    let why = |what: &str| {
        block(format!(
            "agents `git {sub_name}` only `-c <type>/<n>-<slug> {AGENT_START}` or an existing `<type>/<n>-<slug>` branch ({what}); restore files with `git restore` or `git checkout -- <path>`"
        ))
    };
    let mut create: Option<&str> = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 0;
    while let Some(a) = rest.get(i) {
        i += 1;
        match a.as_str() {
            "-b" | "-c" | "--create" => {
                let Some(n) = rest.get(i) else {
                    return why("no branch name");
                };
                create = Some(n);
                i += 1;
            }
            "-B" | "-C" | "--force-create" | "--orphan" | "--detach" | "-d" | "-" => {
                return why(&format!("`{a}`"));
            }
            a if a.starts_with("--create=") => create = Some(&a["--create=".len()..]),
            a if a.starts_with("--orphan") || a.starts_with("--force-create") => {
                return why(&format!("`{a}`"));
            }
            a if a.starts_with('-') => {}
            a => positional.push(a),
        }
    }
    match (create, positional.as_slice()) {
        (Some(n), [start]) if is_agent_branch(n) && *start == AGENT_START => Verdict::Allow,
        (Some(n), _) if !is_agent_branch(n) => why(&format!("`{n}` is not an agent branch")),
        (Some(_), _) => why(&format!("a new branch starts from `{AGENT_START}`")),
        (None, []) => Verdict::Allow,
        (None, [b]) if is_agent_branch(b) => Verdict::Allow,
        (None, _) => why(&format!(
            "`{}` is not an agent branch",
            positional.join(" ")
        )),
    }
}

/// An agent's `git push`: only the current agent branch, never a delete or a
/// tag.
fn check_agent_push(args: &[String], current: &str) -> Verdict {
    let mut positional = Vec::new();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        i += 1;
        if long_is(a, "--delete", 4)
            || a.strip_prefix('-')
                .is_some_and(|s| !s.starts_with('-') && s.contains('d'))
        {
            return block("agents do not delete branches");
        }
        if long_is(a, "--tags", 4) || long_is(a, "--follow-tags", 4) {
            return block("agents do not push tags");
        }
        if matches!(
            a.as_str(),
            "-o" | "--push-option" | "--repo" | "--receive-pack" | "--exec"
        ) {
            i += 1;
        } else if !a.starts_with('-') {
            positional.push(a.as_str());
        }
    }
    if !is_agent_branch(current) {
        return block(format!(
            "agents push only their own `<type>/<n>-<slug>` branch, and `{current}` is not one"
        ));
    }
    for spec in positional.get(1..).unwrap_or_default() {
        let (src, dst) = spec.split_once(':').unwrap_or((spec, spec));
        let dst = dst.strip_prefix("refs/heads/").unwrap_or(dst);
        let src_ok = src.eq_ignore_ascii_case("HEAD") || src == "@" || src == current;
        let dst_ok = dst == current
            || (!spec.contains(':') && (dst.eq_ignore_ascii_case("HEAD") || dst == "@"));
        if src.is_empty() {
            return block("agents do not delete branches");
        }
        if !(src_ok && dst_ok) {
            return block(format!(
                "agents push only their current branch `{current}`, not `{spec}`"
            ));
        }
    }
    Verdict::Allow
}

fn check_git(args: &[String], current: &str, agent: bool) -> Verdict {
    let sub = match git_subcommand(args) {
        Ok(i) => i,
        Err(v) => return v,
    };
    let Some(sub_name) = args.get(sub) else {
        return Verdict::Allow;
    };
    let rest = &args[sub + 1..];
    if rest
        .iter()
        .any(|a| a.len() >= 6 && "--no-verify".starts_with(a.as_str()))
    {
        return block("`--no-verify` skips the hooks that guard commits and pushes");
    }
    if agent {
        let v = match sub_name.as_str() {
            "checkout" | "switch" => check_agent_switch(sub_name, rest),
            "push" => check_agent_push(rest, current),
            "clean"
                if rest.iter().any(|a| {
                    a.strip_prefix('-').is_some_and(|s| {
                        !s.starts_with('-') && (s.contains('x') || s.contains('X'))
                    })
                }) =>
            {
                block("`git clean -x` deletes ignored files: station.toml and the guard's build")
            }
            _ => Verdict::Allow,
        };
        if v != Verdict::Allow {
            return v;
        }
    }
    let positional = || rest.iter().filter(|a| !a.starts_with('-'));
    match sub_name.as_str() {
        "push" => check_push(rest, current),
        "config" => {
            let reads = rest.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "--get"
                        | "--get-all"
                        | "--get-regexp"
                        | "--list"
                        | "-l"
                        | "get"
                        | "list"
                        | "--show-origin"
                )
            });
            match positional().find(|a| risky_config(a)) {
                Some(k) if !reads => block(format!(
                    "`git config {k}` changes how pushes, aliases or hooks work"
                )),
                _ => Verdict::Allow,
            }
        }
        "branch" => {
            let has = |flags: &[&str]| rest.iter().any(|a| flags.contains(&a.as_str()));
            let names: Vec<&String> = positional().collect();
            let target: Vec<&String> = if has(&["-D", "-d", "--delete", "-m", "-M", "--move"]) {
                names.clone()
            } else if has(&["-c", "-C", "--copy"]) {
                names.last().into_iter().copied().collect()
            } else if has(&["-f", "--force"]) {
                names.first().into_iter().copied().collect()
            } else {
                Vec::new()
            };
            match target.iter().find(|b| is_protected(b)) {
                Some(b) => block(format!(
                    "`git branch` would change the protected branch `{b}`"
                )),
                None => Verdict::Allow,
            }
        }
        "update-ref" => {
            if rest.iter().any(|a| a == "--stdin") {
                return block("`git update-ref --stdin` cannot be checked");
            }
            let mut i = 0;
            let mut first = None;
            while let Some(a) = rest.get(i) {
                if a == "-m" {
                    i += 2;
                    continue;
                }
                if !a.starts_with('-') {
                    first = Some(a);
                    break;
                }
                i += 1;
            }
            match first.filter(|r| is_protected(r)) {
                Some(r) => block(format!("`git update-ref` would move `{r}`")),
                None => Verdict::Allow,
            }
        }
        "fetch" => match positional()
            .skip(1)
            .filter_map(|s| s.split_once(':').map(|(_, d)| d))
            .find(|d| is_protected(d))
        {
            Some(d) => block(format!("`git fetch` would update the local `{d}`")),
            None => Verdict::Allow,
        },
        "checkout" | "switch" => {
            match rest
                .iter()
                .position(|a| a == "-B" || a == "-C")
                .and_then(|p| rest.get(p + 1))
                .filter(|b| is_protected(b))
            {
                Some(b) => block(format!(
                    "`git {sub_name}` would reset the protected branch `{b}`"
                )),
                None => Verdict::Allow,
            }
        }
        "subtree" | "send-pack" => match rest.iter().find(|a| is_protected(a)) {
            Some(b) if sub_name != "subtree" || rest.iter().any(|a| a == "push") => {
                block(format!("`git {sub_name}` would write to `{b}`"))
            }
            _ => Verdict::Allow,
        },
        "commit"
            if rest.iter().any(|a| {
                a.starts_with('-')
                    && !a.starts_with("--")
                    && a[1..].chars().all(|c| c.is_ascii_alphabetic())
                    && a.contains('n')
            }) =>
        {
            block("`git commit -n` skips the commit hooks")
        }
        "commit" | "merge" | "rebase" | "reset" | "cherry-pick" | "revert" | "am" | "pull"
            if is_protected(current) =>
        {
            block(format!(
                "`git {sub_name}` would change `{current}`, a protected branch; work on a `<type>/<slug>` branch"
            ))
        }
        _ => Verdict::Allow,
    }
}

/// Whether a long option `a` (maybe `--x=y`) is `full` or an abbreviation of
/// it git would take (at least `min` characters).
fn long_is(a: &str, full: &str, min: usize) -> bool {
    let name = a.split('=').next().unwrap_or(a);
    name.starts_with("--") && name.len() >= min && full.starts_with(name)
}

fn check_push(args: &[String], current: &str) -> Verdict {
    let mut delete = false;
    let mut positional = Vec::new();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        i += 1;
        if long_is(a, "--force", 4)
            || long_is(a, "--force-with-lease", 4)
            || long_is(a, "--force-if-includes", 4)
        {
            return block("force pushes are not allowed");
        }
        if long_is(a, "--all", 4) || long_is(a, "--mirror", 4) || long_is(a, "--branches", 5) {
            return block(format!("`git push {a}` pushes every branch"));
        }
        if long_is(a, "--prune", 5) {
            return block("`git push --prune` deletes branches");
        }
        if long_is(a, "--delete", 4) {
            delete = true;
        } else if matches!(
            a.as_str(),
            "-o" | "--push-option" | "--repo" | "--receive-pack" | "--exec"
        ) {
            i += 1;
        } else if let Some(short) = a
            .strip_prefix('-')
            .filter(|s| !s.starts_with('-') && !s.is_empty())
        {
            if short.contains('f') {
                return block("force pushes are not allowed");
            }
            delete |= short.contains('d');
        } else if !a.starts_with("--") {
            positional.push(a.as_str());
        }
    }
    let refspecs = positional.get(1..).unwrap_or_default();
    if refspecs.is_empty() {
        return match is_protected(current) {
            true => block(format!(
                "`git push` would push `{current}`, a protected branch"
            )),
            false => Verdict::Allow,
        };
    }
    for spec in refspecs {
        if spec.starts_with('+') {
            return block("force pushes (`+refspec`) are not allowed");
        }
        if spec.contains('*') {
            return block("glob refspecs push many branches at once");
        }
        let dst = match spec.split_once(':') {
            Some((_, dst)) => dst,
            None if spec.eq_ignore_ascii_case("HEAD") || *spec == "@" => current,
            None => spec,
        };
        if is_protected(dst) {
            let what = if delete || spec.starts_with(':') {
                "delete"
            } else {
                "push to"
            };
            return block(format!(
                "`git push` would {what} `{dst}`, a protected branch"
            ));
        }
    }
    Verdict::Allow
}

/// The marker of a station-run report. Only the station runner (run.ps1,
/// outside AI sessions) may post it: the merge gate trusts it.
const STATION_MARKER: &str = "agent:station-run";
/// The reviewer's marker (its verdict, `merge::reviewer_marker`, starts with
/// it): the merge gate trusts the verdict, so only the reviewer agent posts it.
const REVIEWER_MARKER: &str = "agent:reviewer";

/// In agent sessions, a gh command that writes must not carry a marker the
/// merge gate trusts (the station run's; the reviewer's, but for the
/// reviewer agent `name`), inline or in a body file (an unreadable file is
/// blocked).
fn check_marker_forgery(args: &[String], repo: &Path, name: Option<&str>) -> Verdict {
    let writes = args.first().map(String::as_str) == Some("api")
        && args.iter().any(|a| {
            matches!(
                a.as_str(),
                "-X" | "-f" | "-F" | "--field" | "--raw-field" | "--input" | "--method"
            ) || a.starts_with("--input=")
                || a.starts_with("--method=")
                || a.starts_with("--field=")
                || a.starts_with("--raw-field=")
                || (a.starts_with("-X") || a.starts_with("-f") || a.starts_with("-F"))
                    && a.len() > 2
                    && !a.starts_with("--")
        })
        || args.iter().any(|a| {
            matches!(
                a.as_str(),
                "comment" | "review" | "edit" | "create" | "close" | "reopen"
            )
        });
    if !writes {
        return Verdict::Allow;
    }
    let reviewer = name == Some("reviewer");
    let forged = |s: &str| {
        let s = s.to_ascii_lowercase();
        if s.contains(STATION_MARKER) {
            Some("the station-run marker is the station runner's, not an agent's")
        } else if !reviewer && s.contains(REVIEWER_MARKER) {
            Some("the reviewer marker (its verdict) is the reviewer agent's alone")
        } else {
            None
        }
    };
    let mut files: Vec<String> = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if let Some(why) = forged(a) {
            return block(why);
        }
        let next = args.get(i + 1).map(String::as_str);
        // (value, whether the whole value is a file name)
        let value = match a.as_str() {
            "--body-file" | "--input" => next.map(|v| (v, true)),
            "-F" | "--field" => next.map(|v| (v, false)),
            _ => a
                .strip_prefix("--body-file=")
                .or_else(|| a.strip_prefix("--input="))
                .map(|v| (v, true))
                .or_else(|| {
                    a.strip_prefix("--field=")
                        .or_else(|| a.strip_prefix("-F").filter(|_| !a.starts_with("--")))
                        .filter(|v| !v.is_empty())
                        .map(|v| (v, false))
                }),
        };
        if let Some((v, is_file)) = value {
            // `key=@file` reads a file; `key=text` was checked inline; a
            // bare value of `-F` (gh pr comment's `--body-file`) is a file.
            match v.split_once("=@") {
                Some((_, f)) if !is_file => files.push(f.to_string()),
                None if v.contains('=') && !is_file => {}
                _ => files.push(v.trim_start_matches('=').to_string()),
            }
        }
    }
    for f in files {
        if f == "-" {
            return block("a body from stdin cannot be checked for the gate's markers");
        }
        match std::fs::read_to_string(repo.join(&f)) {
            Ok(text) => {
                if let Some(why) = forged(&text) {
                    return block(why);
                }
            }
            Err(_) => {
                return block(format!(
                    "cannot read `{f}` to check it for the gate's markers"
                ));
            }
        }
    }
    Verdict::Allow
}

/// Every value of `--base` / `-B` (`--base x`, `--base=x`, `-B x`, `-Bx`,
/// `-B=x`) in `args`.
fn gh_pr_create_bases(args: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if a == "--base" || a == "-B" {
            // An empty quoted value is dropped by the tokenizer, so the
            // next option would read as the base: that is no base.
            found.extend(args.get(i + 1).filter(|v| !v.starts_with('-')).cloned());
        } else if let Some(v) = a.strip_prefix("--base=") {
            found.push(v.to_string());
        } else if let Some(v) = a.strip_prefix("-B") {
            found.push(v.trim_start_matches('=').to_string());
        }
    }
    // `--base=` or `--base ""` names no branch: gh takes the default one.
    found.retain(|b| !b.trim_matches(['"', '\'']).trim().is_empty());
    found
}

/// `staging` or `main`, however spelled (case, quotes, `refs/heads/`, `origin/`).
fn is_release_base(b: &str) -> bool {
    let b = b.trim_matches(['"', '\'']).to_ascii_lowercase();
    let b = b.strip_prefix("refs/heads/").unwrap_or(&b);
    let b = b.strip_prefix("origin/").unwrap_or(b);
    matches!(b, "staging" | "main")
}

/// The project this fork comes from. Sessions only read it: what is worth
/// sending there, a person sends by hand.
const UPSTREAM: &str = "larpcity/larp";

/// A `gh` call that names the upstream project (`-R`, a URL, an API path)
/// may only read it: view, list, diff, search, or an API GET.
fn check_gh_upstream(args: &[String], words: &[&str]) -> Verdict {
    if !args
        .iter()
        .any(|a| a.to_ascii_lowercase().contains(UPSTREAM))
    {
        return Verdict::Allow;
    }
    let reads = match words {
        [
            "issue" | "pr" | "run" | "release",
            "view" | "list" | "status" | "diff" | "checks",
            ..,
        ]
        | ["search", ..]
        | ["repo", "view", ..] => true,
        ["api", ..] => {
            let get = args.windows(2).any(|w| {
                matches!(w[0].as_str(), "-X" | "--method") && w[1].eq_ignore_ascii_case("GET")
            }) || args
                .iter()
                .any(|a| a.eq_ignore_ascii_case("-XGET") || a.eq_ignore_ascii_case("--method=GET"));
            let other_method = args.iter().any(|a| {
                a == "-X" || a == "--method" || a.starts_with("--method=") || a.starts_with("-X")
            });
            let fields = args.iter().any(|a| {
                a.starts_with("-f")
                    || a.starts_with("-F")
                    || a.starts_with("--field")
                    || a.starts_with("--raw-field")
                    || a.starts_with("--input")
            });
            get || (!other_method && !fields)
        }
        _ => false,
    };
    if reads {
        Verdict::Allow
    } else {
        block(format!(
            "{UPSTREAM} is the upstream project: sessions only read it; a person sends work there by hand"
        ))
    }
}

fn check_gh(args: &[String], agent: bool) -> Verdict {
    let mut words = Vec::new();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if a == "-R" || a == "--repo" {
            i += 2;
            continue;
        }
        if !a.starts_with('-') {
            words.push(a.as_str());
        }
        i += 1;
    }
    let help = args.iter().any(|a| a == "--help" || a == "-h");
    let v = check_gh_upstream(args, &words);
    if v != Verdict::Allow {
        return v;
    }
    if agent && !help {
        match words.as_slice() {
            ["issue", w @ ("delete" | "transfer" | "develop"), ..] => {
                return block(format!("`gh issue {w}` is for people"));
            }
            ["label", w @ ("delete" | "edit" | "clone"), ..] => {
                return block(format!(
                    "`gh label {w}`: the workflow's labels are changed by people"
                ));
            }
            ["pr", "checkout", ..] => {
                return block(format!(
                    "`gh pr checkout` can check out any branch; use `git switch <type>/<n>-<slug>` (or `-c … {AGENT_START}`)"
                ));
            }
            ["release" | "secret" | "variable" | "ruleset", ..]
            | ["workflow", "disable" | "enable", ..] => {
                return block(format!(
                    "`gh {}` is for people",
                    words[..2.min(words.len())].join(" ")
                ));
            }
            _ => {}
        }
    }
    match words.as_slice() {
        ["pr", rest @ ..] if rest.contains(&"merge") && !help => {
            return block("`gh pr merge`: only the merge script merges");
        }
        ["pr", "review", ..]
            if args.iter().any(|a| {
                let a = a.to_ascii_lowercase();
                a.starts_with("--approve")
                    || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('a'))
            }) =>
        {
            return block(
                "`gh pr review --approve`: an approval is a person's, and agents run as one",
            );
        }
        ["pr", "edit", ..]
            if args
                .iter()
                .any(|a| a == "--base" || a == "-B" || a.starts_with("--base=")) =>
        {
            return block("`gh pr edit --base`: agent PRs target agents/next");
        }
        ["pr", "create", ..] if !help && gh_pr_create_bases(args).is_empty() => {
            return block(
                "`gh pr create` without `--base`: it would target the default branch; give `--base agents/next`",
            );
        }
        ["pr", "create", ..] if gh_pr_create_bases(args).iter().any(|b| is_release_base(b)) => {
            return block(
                "`gh pr create --base staging|main`: only the release loop opens those PRs",
            );
        }
        ["alias", "set" | "import", ..] => return block("`gh alias` can hide a merge"),
        ["repo", "delete" | "rename" | "edit" | "archive", ..] => {
            return block("changing the repository itself is for its admins");
        }
        _ => {}
    }
    match args.first().map(String::as_str) {
        Some("api") => check_gh_api(&args[1..], agent),
        _ => Verdict::Allow,
    }
}

/// `gh api` calls that write are allowed only to labels and comments: the
/// board the agents keep. Everything else that writes is for people.
fn check_gh_api(args: &[String], agent: bool) -> Verdict {
    let mut method: Option<String> = None;
    let mut fields = false;
    let mut input = false;
    // Every `-f`/`-F` value (`key=value`).
    let mut values: Vec<String> = Vec::new();
    let mut path: Option<String> = None;
    let mut i = 0;
    while let Some(a) = args.get(i) {
        let s = a.as_str();
        if s == "-X" || s == "--method" {
            method = args.get(i + 1).map(|m| m.to_ascii_uppercase());
            i += 2;
        } else if let Some(m) = s.strip_prefix("--method=").or_else(|| s.strip_prefix("-X")) {
            method = Some(m.to_ascii_uppercase());
            i += 1;
        } else if matches!(s, "-f" | "-F" | "--field" | "--raw-field" | "--input") {
            fields = true;
            input |= s == "--input";
            values.extend(args.get(i + 1).cloned());
            i += 2;
        } else if let Some(v) = s
            .strip_prefix("--field=")
            .or_else(|| s.strip_prefix("--raw-field="))
            .or_else(|| s.strip_prefix("-f"))
            .or_else(|| s.strip_prefix("-F"))
        {
            fields = true;
            values.push(v.to_string());
            i += 1;
        } else if s.starts_with("--input=") {
            fields = true;
            input = true;
            i += 1;
        } else if matches!(
            s,
            "-H" | "--header"
                | "-q"
                | "--jq"
                | "-t"
                | "--template"
                | "--hostname"
                | "--cache"
                | "-p"
                | "--preview"
        ) {
            i += 2;
        } else {
            if !s.starts_with('-') && path.is_none() {
                path = Some(s.to_ascii_lowercase());
            }
            i += 1;
        }
    }
    let Some(path) = path else {
        return Verdict::Allow;
    };
    if path == "graphql" {
        // Only a document written out in the command can be checked: none
        // from a file or stdin (`@`, `--input`) or the shell (`$(…)`, `` ` ``).
        if input {
            return block("`gh api graphql --input`: a GraphQL body from a file cannot be checked");
        }
        if let Some(v) = values
            .iter()
            .find(|v| v.contains('@') || v.contains("$(") || v.contains('`'))
        {
            return block(format!(
                "`gh api graphql` field `{v}` reads a file, stdin or a command, so it cannot be checked"
            ));
        }
        let text = args.join(" ").to_ascii_lowercase();
        return match text.contains("mutation") {
            true => block("GraphQL mutations through `gh api` are for people"),
            false => Verdict::Allow,
        };
    }
    let writes = method.as_deref().map_or(fields, |m| m != "GET");
    if !writes {
        return Verdict::Allow;
    }
    let p = path.split('?').next().unwrap_or(&path).trim_matches('/');
    let seg: Vec<&str> = p.split('/').collect();
    let board = matches!(
        seg.as_slice(),
        ["repos", _, _, "issues", _, "labels", ..]
            | ["repos", _, _, "issues", _, "comments"]
            | ["repos", _, _, "pulls", _, "comments" | "reviews"]
    ) || (!agent && matches!(seg.as_slice(), ["repos", _, _, "labels", ..]));
    // A review on a pull request may comment but not approve (the account is
    // a person's, and its approval satisfies the rulesets).
    let reviews = matches!(seg.as_slice(), ["repos", _, _, "pulls", _, "reviews", ..]);
    if reviews
        && args.iter().any(|a| {
            let flat: String = a
                .to_ascii_lowercase()
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            flat.contains("event=approve")
                || flat.starts_with("--input")
                || flat.contains("\"approve\"")
        })
    {
        return block("`gh api` approving a pull request: approvals are a person's");
    }
    match board {
        true => Verdict::Allow,
        false => block(format!(
            "`gh api` writes to `{p}`: agents only write labels and comments"
        )),
    }
}

/// A path as Windows resolves it: absolute, short names and links expanded
/// for the part that exists, trailing dots and spaces dropped, lowercase,
/// `\`-separated. `None` for forms that hide the file (alternate data
/// streams, drive-relative paths).
fn resolve(path: &Path, base: &Path) -> Option<String> {
    let mut raw = path.to_string_lossy().replace('/', "\\");
    for prefix in [r"\\?\UNC\", r"\\?\", r"\\.\"] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            raw = if prefix.ends_with(r"UNC\") {
                format!(r"\\{rest}")
            } else {
                rest.to_string()
            };
        }
    }
    let lower = raw.to_ascii_lowercase();
    for host in [r"\\localhost\", r"\\127.0.0.1\"] {
        if let Some(rest) = lower.strip_prefix(host)
            && let Some((share, tail)) = rest.split_once('\\')
            && let Some(drive) = share.strip_suffix('$').filter(|d| d.len() == 1)
        {
            raw = format!(r"{drive}:\{}", &raw[raw.len() - tail.len()..]);
        }
    }
    let joined = match raw.as_bytes().get(1) == Some(&b':') || raw.starts_with(r"\\") {
        true => raw,
        false => format!(r"{}\{raw}", base.to_string_lossy().replace('/', "\\")),
    };
    if joined.char_indices().any(|(i, c)| c == ':' && i != 1)
        || (joined.as_bytes().get(1) == Some(&b':') && joined.as_bytes().get(2) != Some(&b'\\'))
    {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for p in joined.split('\\') {
        let p = if p == "." || p == ".." {
            p
        } else {
            p.trim_end_matches(['.', ' '])
        };
        match p {
            "" | "." => {}
            ".." => {
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            p => parts.push(p.to_string()),
        }
    }
    let unc = joined.starts_with(r"\\");
    let rebuild = |n: usize| {
        let s = parts[..n].join("\\");
        if unc {
            format!(r"\\{s}")
        } else if n == 1 {
            format!(r"{s}\")
        } else {
            s
        }
    };
    for n in (1..=parts.len()).rev() {
        if let Ok(real) = std::fs::canonicalize(rebuild(n)) {
            let mut real = real.to_string_lossy().to_string();
            if let Some(r) = real.strip_prefix(r"\\?\UNC\") {
                real = format!(r"\\{r}");
            } else if let Some(r) = real.strip_prefix(r"\\?\") {
                real = r.to_string();
            }
            let mut out = real.trim_end_matches('\\').to_string();
            for rest in &parts[n..] {
                out.push('\\');
                out.push_str(rest);
            }
            return Some(out.to_ascii_lowercase());
        }
    }
    Some(
        rebuild(parts.len())
            .trim_end_matches('\\')
            .to_ascii_lowercase(),
    )
}

fn under(path: &str, dir: &str) -> bool {
    path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('\\'))
}

/// Checks a file an Edit or Write would change.
pub fn check_write_with(path: &Path, ctx: &Ctx) -> Verdict {
    let Some(p) = resolve(path, ctx.repo) else {
        return block("that path form (a stream or drive-relative path) cannot be checked");
    };
    let Some(root) = resolve(ctx.repo, ctx.repo) else {
        return block("the repository path cannot be resolved");
    };
    if ctx.agent
        && let Some(n) = ctx.name.filter(|n| SCRATCH_WRITERS.contains(n))
        && !p
            .strip_prefix(&format!(r"{root}\agent-runs\{n}-"))
            .is_some_and(|rest| rest.ends_with(".md") && !rest.contains('\\'))
    {
        return block(
            "this agent writes only `agent-runs/<agent>-<n>.md` (a long comment, posted with `--body-file`)",
        );
    }
    if let Some(g) = ctx.game_dir.and_then(|g| resolve(g, ctx.repo))
        && under(&p, &g)
    {
        return block("the game's folder is read-only for sessions");
    }
    if let Some(a) = ctx.appdata.and_then(|a| resolve(a, ctx.repo))
        && under(&p, &format!(r"{a}\larp"))
    {
        return block("the larp cache is written by larp itself, not by sessions");
    }
    if under(&p, &format!(r"{root}\.git")) {
        return block("git's own files are changed through git");
    }
    for g in GUARD_PATHS.iter().filter(|_| ctx.agent) {
        let full = format!(
            r"{root}\{}",
            g.trim_end_matches('/')
                .replace('/', "\\")
                .to_ascii_lowercase()
        );
        if (g.ends_with('/') && under(&p, &full)) || p == full {
            return block(format!(
                "`{g}` builds, runs or configures the guard: only people change it"
            ));
        }
    }
    if let Some(h) = ctx.home.and_then(|h| resolve(h, ctx.repo))
        && HOME_SETTINGS
            .iter()
            .any(|s| p == format!(r"{h}\{}", s.replace('/', "\\")))
    {
        return block("your own Claude Code settings are changed by you, not by sessions");
    }
    Verdict::Allow
}

/// [`check_write_with`] for this PC: the station's game folder and the
/// environment's `%LOCALAPPDATA%` and home folder.
pub fn check_write(path: &Path, repo: &Path, station: Option<&Station>) -> Verdict {
    let appdata = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let name = std::env::var("VICTORY_AGENT_NAME").ok();
    let ctx = Ctx {
        agent: std::env::var_os("VICTORY_AGENT").is_some_and(|v| v == "1"),
        name: name.as_deref(),
        current: "",
        repo,
        game_dir: station.and_then(|s| s.game_dir.as_deref()),
        appdata: appdata.as_deref(),
        home: home.as_deref(),
    };
    check_write_with(path, &ctx)
}

/// The `pre-push` hook's check, on the refs git resolved (stdin lines
/// `<local ref> <local sha> <remote ref> <remote sha>`). `is_ancestor(a, b)`:
/// whether commit `a` is in `b`'s history.
pub fn check_push_lines(
    stdin: &str,
    is_ancestor: impl Fn(&str, &str) -> bool,
    agent: bool,
) -> Verdict {
    let zero = |s: &str| s.bytes().all(|b| b == b'0');
    for line in stdin.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let [local_ref, local_sha, remote_ref, remote_sha] = f.as_slice() else {
            continue;
        };
        if agent {
            if zero(local_sha) {
                return block(format!("agents do not delete branches (`{remote_ref}`)"));
            }
            if !remote_ref.starts_with("refs/heads/")
                || !is_agent_branch(remote_ref)
                || !(*local_ref == *remote_ref || *local_ref == "HEAD")
            {
                return block(format!(
                    "agents push only their own `<type>/<n>-<slug>` branch to itself, not `{local_ref}` to `{remote_ref}`"
                ));
            }
        }
        if remote_ref.starts_with("refs/heads/") && is_protected(remote_ref) {
            let what = if zero(local_sha) { "delete" } else { "push to" };
            return block(format!(
                "this push would {what} `{remote_ref}`, a protected branch"
            ));
        }
        if !zero(local_sha) && !zero(remote_sha) && !is_ancestor(remote_sha, local_sha) {
            return block(format!(
                "this push to `{remote_ref}` is not a fast-forward (a force push)"
            ));
        }
    }
    Verdict::Allow
}

#[cfg(test)]
mod tests {
    use super::*;

    const ON_FEATURE: &str = "fix/12-tile-slack";

    fn blocked(cmd: &str, current: &str) -> bool {
        matches!(check_command_on(cmd, current), Verdict::Block(_))
    }

    #[test]
    fn blocks_gh_pr_create_into_staging_or_main() {
        for cmd in [
            "gh pr create --base staging --title x",
            "gh pr create --base=staging",
            "gh pr create -B staging",
            "gh pr create -Bstaging",
            "gh pr create -B=main",
            "gh pr create --head agents/next --base MAIN",
            "gh pr create --base \"staging\" --draft",
            "gh pr create --base origin/staging",
            "gh pr create --base refs/heads/main",
        ] {
            assert!(blocked(cmd, ON_FEATURE), "{cmd}");
        }
        assert!(!blocked(
            "gh pr create --base agents/next --draft --title x",
            ON_FEATURE
        ));
        for cmd in [
            "gh pr create --title x",
            "gh pr create --draft --fill",
            "gh pr create --head agents/next --title staging",
        ] {
            assert!(blocked(cmd, ON_FEATURE), "{cmd}");
        }
        assert!(!blocked("gh pr create -B agents/next --fill", ON_FEATURE));
    }

    #[test]
    fn blocks_pushes_to_protected_branches() {
        for cmd in [
            "git push origin main",
            "git push origin HEAD:main",
            "git push origin HEAD:refs/heads/staging",
            "git push origin agents/next",
            "git push origin perf/buffer-pools",
            "git push origin Sam_Belobug",
            "git push origin sam_belobug",
            "git push origin Damian_x",
            "git push origin Main",
            "git push origin fix/1-x:main",
            "git push https://github.com/o/r.git main",
        ] {
            assert!(blocked(cmd, ON_FEATURE), "{cmd}");
        }
    }

    #[test]
    fn blocks_force_pushes() {
        for cmd in [
            "git push --force origin fix/1-x",
            "git push -f origin fix/1-x",
            "git push --force-with-lease origin fix/1-x",
            "git push --force-with-lease=fix/1-x origin fix/1-x",
            "git push origin +fix/1-x",
            "git push -uf origin fix/1-x",
        ] {
            assert!(blocked(cmd, ON_FEATURE), "{cmd}");
        }
    }

    #[test]
    fn blocks_pushes_of_everything_or_deletes() {
        for cmd in [
            "git push --all origin",
            "git push --mirror origin",
            "git push origin --delete staging",
            "git push origin -d main",
            "git push origin :staging",
        ] {
            assert!(blocked(cmd, ON_FEATURE), "{cmd}");
        }
    }

    #[test]
    fn bare_push_takes_the_current_branch() {
        assert!(blocked("git push", "main"));
        assert!(blocked("git push origin", "Sam_Belobug"));
        assert!(blocked("git push origin HEAD", "staging"));
        assert!(!blocked("git push", ON_FEATURE));
        assert!(!blocked("git push origin HEAD", ON_FEATURE));
    }

    #[test]
    fn finds_git_behind_options_chains_and_wrappers() {
        for cmd in [
            r"git -C C:\repo push origin main",
            "git -c user.name=x push origin main",
            "cargo test; git push origin main",
            "cargo test && git push origin main",
            "cargo test || git push origin main",
            "echo x | git push origin main",
            "cargo test\ngit push origin main",
            "bash -c \"git push origin main\"",
            "sh -c 'git push origin main'",
            "powershell -NoProfile -Command \"git push origin main\"",
            "cmd /c git push origin main",
            "& git push origin main",
            "& 'C:\\Program Files\\Git\\cmd\\git.exe' push origin main",
            "git.exe push origin main",
            "GIT_TRACE=1 git push origin main",
            "$env:X = 1; git push origin main",
        ] {
            assert!(blocked(cmd, ON_FEATURE), "{cmd}");
        }
    }

    #[test]
    fn blocks_merging_through_gh() {
        for cmd in [
            "gh pr merge 12 --squash",
            "gh pr merge --auto 12",
            "gh api repos/o/r/merges -f base=main",
            "gh api -X PUT repos/o/r/pulls/12/merge",
            "gh api -X PATCH repos/o/r/git/refs/heads/main -f sha=abc",
            "gh api -X DELETE repos/o/r/git/refs/heads/staging",
            "gh repo delete o/r --yes",
        ] {
            assert!(blocked(cmd, ON_FEATURE), "{cmd}");
        }
    }

    #[test]
    fn blocks_local_changes_to_protected_branches() {
        for cmd in [
            "git branch -D Sam_Belobug",
            "git branch -f main HEAD",
            "git branch -m staging x",
            "git update-ref refs/heads/main HEAD",
        ] {
            assert!(blocked(cmd, ON_FEATURE), "{cmd}");
        }
        for cmd in [
            "git commit -m x",
            "git merge fix/1-x",
            "git rebase fix/1-x",
            "git reset --hard HEAD~1",
            "git cherry-pick abc",
            "git revert abc",
            "git am x.patch",
        ] {
            assert!(blocked(cmd, "main"), "{cmd} on main");
            assert!(blocked(cmd, "Damian_x"), "{cmd} on Damian_x");
            assert!(!blocked(cmd, ON_FEATURE), "{cmd} on a feature branch");
        }
    }

    #[test]
    fn allows_ordinary_work() {
        for cmd in [
            "git push -u origin fix/12-tile-slack",
            "git push origin HEAD:fix/12-tile-slack",
            "git commit -m x",
            "git switch -c fix/13-x origin/agents/next",
            "git fetch origin",
            "git log --oneline main..HEAD",
            "git diff agents/next...HEAD",
            "git branch -D fix/1-old",
            "gh pr create --base agents/next --draft --title \"fix: x\"",
            "gh pr comment 12 -b ok",
            "gh pr view 12 --json title",
            "gh api repos/o/r/pulls/12",
            "cargo test --workspace",
        ] {
            assert_eq!(check_command_on(cmd, ON_FEATURE), Verdict::Allow, "{cmd}");
        }
    }

    #[test]
    fn protected_names() {
        assert!(
            is_protected("main")
                && is_protected("MAIN")
                && is_protected("Sam_Ontwikkel")
                && is_protected("perf/buffer-pools")
        );
        assert!(!is_protected("fix/12-x") && !is_protected("mainline") && !is_protected("samples"));
    }

    /// A loop agent's context (run.ps1 marks those with `VICTORY_AGENT=1`).
    fn ctx() -> Ctx<'static> {
        Ctx {
            agent: true,
            name: None,
            current: ON_FEATURE,
            repo: Path::new(r"C:\work\port"),
            game_dir: Some(Path::new(r"E:\g\leo")),
            appdata: Some(Path::new(r"C:\Users\u\AppData\Local")),
            home: Some(Path::new(r"C:\Users\u")),
        }
    }

    fn write_blocked(path: &str) -> bool {
        matches!(check_write_with(Path::new(path), &ctx()), Verdict::Block(_))
    }

    fn cmd_blocked(cmd: &str) -> bool {
        matches!(check_command(cmd, &ctx()), Verdict::Block(_))
    }

    #[test]
    fn upstream_is_only_read() {
        for cmd in [
            "gh issue comment 2714 -R larpcity/larp --body x",
            "gh issue create --repo LarpCity/larp --title x --body y",
            "gh pr create -R larpcity/larp --base main --title x --body y",
            "gh pr comment https://github.com/larpcity/larp/pull/1 --body x",
            "gh api repos/larpcity/larp/issues/1/comments -f body=x",
            "gh api -X POST repos/larpcity/larp/issues/1/reactions -f content=+1",
            "gh label create x -R larpcity/larp",
            "GH_REPO=larpcity/larp gh issue comment 1 --body x",
            "$env:GH_REPO='larpcity/larp'; gh issue comment 1 --body x",
        ] {
            assert!(cmd_blocked(cmd), "{cmd}");
        }
        for cmd in [
            "gh issue view 2714 -R larpcity/larp",
            "gh issue list -R larpcity/larp --state all --search \"black textures\"",
            "gh pr list -R larpcity/larp --search x",
            "gh pr view 2411 --repo larpcity/larp",
            "gh api -X GET search/commits -f q=\"repo:larpcity/larp shadow\"",
            "gh api repos/larpcity/larp/commits/abc",
            "gh api -X GET repos/larpcity/larp/commits -f path=x -f per_page=20",
        ] {
            assert!(!cmd_blocked(cmd), "{cmd}");
        }
    }

    /// Commands the review of f689a50 found the guard allowed.
    #[test]
    fn blocks_review_bypasses() {
        for cmd in [
            "git checkout main && git merge fix/x && git push",
            "git switch Sam_Belobug; git commit -m x",
            "git -c alias.p=push p origin HEAD:main",
            "git -c remote.origin.push=HEAD:main push",
            "git config remote.origin.push HEAD:main",
            "git config --local alias.p push",
            "git config core.hooksPath /dev/null",
            "git -c core.hooksPath=x push origin fix/1-x",
            "git --config-env core.x=PATH push origin HEAD:main",
            "git push origin HEAD:heads/main",
            "git push origin 'refs/heads/*'",
            "git push --prune origin 'refs/heads/*:refs/heads/*'",
            "git push --mirr origin",
            "git push --force-w origin fix/1-x",
            "git push --al origin",
            "git push --no-verify origin fix/1-x",
            "git commit --no-verify -m x",
            "git commit -n -m x",
            "git fetch . HEAD:main",
            "git checkout -B main",
            "git switch -C staging",
            "git update-ref --stdin",
            "git subtree push --prefix x origin main",
            "(git push origin main)",
            "{ git push origin main; }",
            "if true; then git push origin main; fi",
            "& { git push origin main }",
            "$null = git push origin main",
            "iex 'git push origin main'",
            "Invoke-Expression \"git push origin main\"",
            "Start-Process git -ArgumentList 'push','origin','main'",
            "env git push origin main",
            "command git push origin main",
            "exec git push origin main",
            "time git push origin main",
            "nohup git push origin main",
            "timeout 60 git push origin main",
            "! git push origin main",
            "true & git push origin main",
            "bash -lc 'git push origin main'",
            "powershell -Com 'git push origin main'",
            "powershell -EncodedCommand ZwBpAHQA",
            "python -c \"import subprocess; subprocess.run(['git','push','origin','main'])\"",
            "git push origin ma\\in",
            "git push origin main>/dev/null",
            "gh api graphql -f query='mutation{mergePullRequest(input:{pullRequestId:\"x\"}){clientMutationId}}'",
            "gh alias set m 'pr merge'",
            "gh pr -R o/r merge 12",
            "gh api -XDELETE repos/o/r/git/refs/heads/staging",
            "gh api --method=DELETE repos/o/r/git/refs/heads/staging",
            "gh api -X PUT repos/o/r/contents/a.txt -f branch=main -f message=x",
            "gh api -X POST repos/o/r/branches/main/rename -f new_name=x",
            "gh api repos/o/r/pulls/12/merge/ -X PUT",
            "gh api -X DELETE repos/o/r/rulesets/1",
            "gh pr edit 12 --base main",
            "cargo xtask agents merge 12",
            "cargo xtask agents bootstrap-repo",
            "gh pr review 12 --approve",
            "gh pr review 12 -a",
            "gh pr review --approve --body ok 12",
            "gh pr -R o/r review 12 --approve",
            "gh api -X POST repos/o/r/pulls/12/reviews -f event=APPROVE",
            "gh api repos/o/r/pulls/12/reviews -f event=approve -f body=x",
            "gh api repos/o/r/pulls/12/reviews -fevent=APPROVE",
            "gh api repos/o/r/pulls/12/reviews --field event=APPROVE",
            "gh api repos/o/r/pulls/12/reviews --raw-field=event=APPROVE",
            "gh api -X POST repos/o/r/pulls/12/reviews --input review.json",
            "gh api -X POST repos/o/r/pulls/12/reviews --input -",
            "cargo xtask agents next",
            "cargo xtask agents next --dry-run",
            "cargo xtask agents release-claim 5",
            "cargo xtask agents release-claim 5 --failed triage",
            "cargo clippy --fix --allow-dirty",
            "cargo check --fix",
            "cargo fix --allow-dirty",
        ] {
            assert!(cmd_blocked(cmd), "{cmd}");
        }
    }

    #[test]
    fn review_comments_and_loop_free_commands_stay_allowed() {
        for cmd in [
            "gh pr review 12 --comment --body \"looks fine\"",
            "gh pr review 12 --request-changes --body x",
            "gh api -X POST repos/o/r/pulls/12/reviews -f event=COMMENT -f body=x",
            "gh api -X POST repos/o/r/pulls/12/comments -f body=x",
            "cargo clippy --all-targets -- -D warnings",
            "cargo xtask agents allowed-tools worker",
            "cargo xtask agents station",
        ] {
            assert!(!cmd_blocked(cmd), "{cmd}");
        }
    }

    #[test]
    fn station_run_marker_is_blocked_in_agent_sessions() {
        let dir = std::env::temp_dir().join(format!("guard-marker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("bad.md"),
            "<!-- agent:station-run sha=x -->\nRESULT: PASS",
        )
        .unwrap();
        std::fs::write(dir.join("ok.md"), "looks fine").unwrap();
        std::fs::write(
            dir.join("bad.json"),
            r#"{"body":"<!-- Agent:Station-Run -->"}"#,
        )
        .unwrap();
        let agent = Ctx {
            repo: &dir,
            ..ctx()
        };
        let blocked = |c: &str| matches!(check_command(c, &agent), Verdict::Block(_));
        for cmd in [
            "gh pr comment 5 --body '<!-- agent:station-run sha=abc -->'",
            "gh pr comment 5 -b \"<!-- agent:station-run -->\"",
            "gh issue comment 5 --body=\"x agent:station-run\"",
            "gh pr review 5 --comment -b '<!-- agent:station-run -->'",
            "gh pr comment 5 --body-file bad.md",
            "gh pr comment 5 --body-file=bad.md",
            "gh pr comment 5 -F bad.md",
            "gh pr comment 5 --body-file missing.md",
            "gh pr comment 5 --body-file -",
            "gh pr comment 5 --edit-last --body-file bad.md",
            "gh api -X POST repos/o/r/issues/5/comments -f body='<!-- agent:station-run -->'",
            "gh api repos/o/r/issues/5/comments -f body='agent:station-run'",
            "gh api -X PATCH repos/o/r/issues/comments/9 -F body=@bad.md",
            "gh api -X POST repos/o/r/issues/5/comments --input bad.json",
            "gh api -X POST repos/o/r/issues/5/comments --input=bad.json",
            "gh api -X POST repos/o/r/issues/5/comments --input missing.json",
            "gh api -X POST repos/o/r/issues/5/comments --input -",
        ] {
            assert!(blocked(cmd), "{cmd}");
        }
        for cmd in [
            "gh pr comment 5 --body 'hello'",
            "gh pr comment 5 --body-file ok.md",
            "gh api -X POST repos/o/r/issues/5/comments -f body=hi",
            "gh pr view 5 --json comments --jq '.comments[] | select(.body | contains(\"agent:station-run\"))'",
            "gh api repos/o/r/issues/5/comments",
        ] {
            assert!(!blocked(cmd), "{cmd}");
        }
        let human = Ctx {
            agent: false,
            ..agent
        };
        assert!(matches!(
            check_command(
                "gh pr comment 5 --body '<!-- agent:station-run -->'",
                &human
            ),
            Verdict::Allow
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A comment body is data: the paths it names are not writes. Marker
    /// checks, stdin bodies and real redirects stay blocked.
    #[test]
    fn comment_bodies_may_name_guarded_paths() {
        let dir = std::env::temp_dir().join(format!("guard-body-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("agent-runs")).unwrap();
        std::fs::write(
            dir.join("agent-runs/planner-1.md"),
            "Touch xtask/src/agents/guard.rs and scripts/agents/run.ps1 and .cargo/config.toml\n",
        )
        .unwrap();
        std::fs::write(dir.join("agent-runs/bad.md"), "agent:reviewer").unwrap();
        let planner = Ctx {
            repo: &dir,
            name: Some("planner"),
            ..ctx()
        };
        let verdict = |c: &str| check_command(c, &planner);
        for cmd in [
            "gh issue comment 1 --body 'Edit xtask/src/agents/guard.rs, scripts/agents/run.ps1 and .cargo/config.toml'",
            "gh issue comment 1 --body=\"Edit xtask/src/agents/guard.rs\"",
            "gh pr comment 5 -b 'see xtask/x.rs'",
            "gh pr review 5 --comment --body 'see .githooks/pre-push'",
            "gh issue create --title t --body 'in xtask/'",
            "gh pr edit 5 --body \"change xtask/x.rs\"",
            "gh api -X POST repos/o/r/issues/5/comments -f body='see xtask/x.rs'",
            "gh issue comment 1 --body-file agent-runs/planner-1.md",
            "gh issue comment 1 --body \"a\\\" b\"",
            "gh issue comment 1 --body 'multi\nline xtask/x.rs\n; and && more'",
        ] {
            assert_eq!(verdict(cmd), Verdict::Allow, "{cmd}");
        }
        for cmd in [
            "gh issue comment 1 --body '<!-- agent:reviewer sha=a verdict=approve --> xtask/x.rs'",
            "gh issue comment 1 --body 'x agent:station-run'",
            "gh issue comment 1 --body-file -",
            "gh issue comment 1 --body-file agent-runs/bad.md",
            "gh issue comment 1 --body hi > xtask/x.rs",
            "gh issue comment 1 --body \"$(cat x > xtask/x.rs)\"",
            "echo hi > xtask/x.rs",
            "gh issue comment 1 --body=x>xtask/a",
            "gh issue comment 1 --body \"x\">xtask/a",
            "gh issue comment 1 -bx>xtask/a",
            "gh api repos/o/r/issues/5/comments -f body=x>xtask/a",
            "gh issue comment 1 --body >xtask/a",
            "gh issue comment 1 --body > xtask/a",
            "gh issue comment 1 --body \"a\\\"\" >xtask/a",
            "gh issue comment 1 --body \"a\\\" b\" >xtask/a",
            "gh issue comment 1 --body \"it's $(echo hi > xtask/a.rs) ok's\"",
        ] {
            assert!(matches!(verdict(cmd), Verdict::Block(_)), "{cmd}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Scratch writers (planner, triage, reviewer, analyst) write only in
    /// `agent-runs/`.
    #[test]
    fn scratch_writers_write_only_in_agent_runs() {
        for name in ["planner", "triage", "reviewer", "analyst"] {
            let c = Ctx {
                name: Some(name),
                ..ctx()
            };
            let blocked = |p: &str| matches!(check_write_with(Path::new(p), &c), Verdict::Block(_));
            assert!(
                !blocked(&format!(r"C:\work\port\agent-runs\{name}-1.md")),
                "{name}"
            );
            assert!(!blocked(&format!("agent-runs/{name}-1.md")), "{name}");
            for other in [
                r"C:\work\port\agent-runs\wt-pr1\src\lib.rs",
                r"C:\work\port\agent-runs\release-facts.json",
                r"C:\work\port\agent-runs\staging-pr1.md",
                r"C:\work\port\agent-runs\logs\x.md",
                r"C:\work\port\agent-runs\other-1.md",
                r"C:\work\port\agent-runs\x\..\..\README.md",
            ] {
                assert!(blocked(other), "{name} {other}");
            }
            assert!(blocked(&format!("agent-runs/{name}-1/x.md")), "{name}");
            assert!(
                blocked(r"C:\work\port\crates\larp-gpu\src\lib.rs"),
                "{name}"
            );
            assert!(blocked("README.md"), "{name}");
            assert!(
                blocked(r"C:\work\port\agent-runs\bin\xtask-guard.exe"),
                "{name}"
            );
        }
        let worker = Ctx {
            name: Some("worker"),
            ..ctx()
        };
        assert_eq!(
            check_write_with(Path::new("README.md"), &worker),
            Verdict::Allow
        );
    }

    /// C3 (final review): a GraphQL document from a file, stdin or the shell
    /// cannot be checked for a mutation.
    #[test]
    fn graphql_from_files_stdin_or_the_shell_is_blocked() {
        for cmd in [
            "gh api graphql -F query=@q.graphql",
            "gh api graphql -f query=@q.graphql",
            "gh api graphql --input q.json",
            "gh api graphql --input=q.json",
            "gh api graphql --field=query=@q.graphql",
            "gh api graphql --raw-field=query=@q.graphql",
            "gh api graphql -Fquery=@q.graphql",
            "gh issue view 5 --json body --jq .body | gh api graphql --field=query=@-",
            "gh api graphql -f query=\"$(cat q.graphql)\"",
            "gh api graphql -f query=\"$Q\"",
            "Q=$(cat q); gh api graphql -f query=$Q",
            "gh api graphql -f query=`cat q`",
            "gh api graphql -f query='{ x }' -F id=$ID",
            "gh api graphql -f query='MUTATION { updateRef(input:{}) { clientMutationId } }'",
            "gh api graphql -f query='mut''ation { x }'",
        ] {
            assert!(cmd_blocked(cmd), "{cmd}");
        }
        for cmd in [
            "gh api graphql -f query='{ viewer { login } }'",
            "gh api graphql -f query='query($n: Int!) { repository(owner: \"o\", name: \"r\") { issue(number: $n) { title } } }' -F n=5",
        ] {
            assert_eq!(check_command(cmd, &ctx()), Verdict::Allow, "{cmd}");
        }
    }

    /// C3: `--field=`, `--raw-field=` and glued `-F` forms are read for the
    /// station marker too.
    #[test]
    fn marker_forgery_through_field_forms_is_blocked() {
        let dir = std::env::temp_dir().join(format!("guard-field-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bad.md"), "<!-- agent:station-run sha=x -->").unwrap();
        std::fs::write(dir.join("ok.md"), "fine").unwrap();
        let agent = Ctx {
            repo: &dir,
            ..ctx()
        };
        let blocked = |c: &str| matches!(check_command(c, &agent), Verdict::Block(_));
        for cmd in [
            "gh api repos/o/r/issues/5/comments --field=body=@bad.md",
            "gh api repos/o/r/issues/5/comments -Fbody=@bad.md",
            "gh api repos/o/r/issues/5/comments --field=body=@missing.md",
            "gh api repos/o/r/issues/5/comments --field=body=@-",
            "gh api repos/o/r/issues/5/comments --raw-field=body=agent:station-run",
        ] {
            assert!(blocked(cmd), "{cmd}");
        }
        for cmd in [
            "gh api repos/o/r/issues/5/comments --field=body=@ok.md",
            "gh api repos/o/r/issues/5/comments -Fbody=@ok.md",
            "gh api repos/o/r/issues/5/comments --field=body=hello",
        ] {
            assert_eq!(check_command(cmd, &agent), Verdict::Allow, "{cmd}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// C1 (final review): an agent that checks out a tree without the guard
    /// (`Sam_*` has no guard-hook.sh) would run unguarded. Agents switch only
    /// to a new `<type>/<n>-<slug>` from `origin/agents/next` or to an
    /// existing one.
    #[test]
    fn agents_switch_only_to_agent_branches() {
        for cmd in [
            "git switch Sam_Belobug",
            "git checkout Sam_Belobug",
            "git checkout main",
            "git switch staging",
            "git switch -c fix/13-x Sam_Belobug",
            "git switch -c fix/13-x agents/next",
            "git switch -c fix/13-x",
            "git switch -c my-branch origin/agents/next",
            "git checkout -b fix/13-x origin/main",
            "git switch -C fix/13-x origin/agents/next",
            "git switch --detach origin/Sam_Belobug",
            "git switch -d origin/main",
            "git checkout --detach",
            "git checkout abc1234",
            "git checkout origin/fix/12-x",
            "git checkout --orphan fix/13-x",
            "git switch -",
            "git checkout .",
            "gh pr checkout 12",
            "git clean -fdx",
            "git clean -fX",
            "git clean -x -f",
        ] {
            assert!(cmd_blocked(cmd), "{cmd}");
        }
        for cmd in [
            "git switch -c fix/13-tile-slack origin/agents/next",
            "git checkout -b feat/31-fsr-bridge origin/agents/next",
            "git switch fix/12-tile-slack",
            "git checkout fix/12-tile-slack",
            "git switch -q docs/40-roadmap",
            "git checkout -- crates/larp-gpu/src/lib.rs",
            "git checkout HEAD -- crates/larp-gpu/src/lib.rs",
            "git clean -fd",
        ] {
            assert_eq!(check_command(cmd, &ctx()), Verdict::Allow, "{cmd}");
        }
        let person = Ctx {
            agent: false,
            ..ctx()
        };
        for cmd in [
            "git checkout main",
            "git switch Sam_Belobug",
            "gh pr checkout 12",
        ] {
            assert_eq!(check_command(cmd, &person), Verdict::Allow, "{cmd}");
        }
    }

    /// I6 (final review): agents do not delete or move issues or labels, and
    /// push only their current `<type>/<n>-…` branch, never deleting one.
    #[test]
    fn agents_cannot_delete_issues_labels_or_other_branches() {
        for cmd in [
            "gh issue delete 5 --yes",
            "gh issue transfer 5 o/other",
            "gh issue develop 5 --name x",
            "gh -R o/r issue delete 5",
            "gh label delete status:ready --yes",
            "gh label edit status:needs-human --name x",
            "gh api -X DELETE repos/o/r/labels/status:ready",
            "gh api -X PATCH repos/o/r/labels/status:ready -f new_name=x",
            "gh api -X POST repos/o/r/labels -f name=x",
            "gh release create v1 x.bin",
            "gh workflow disable ci.yml",
            "gh secret set X -b y",
            "git push origin --delete fix/1-old",
            "git push origin :fix/1-old",
            "git push origin -d fix/1-old",
            "git push origin fix/13-other",
            "git push origin HEAD:fix/13-other",
            "git push origin abc123:fix/12-tile-slack",
            "git push origin v1",
            "git push --tags origin",
            "git push origin fix/12-tile-slack fix/13-other",
        ] {
            assert!(cmd_blocked(cmd), "{cmd}");
        }
        for cmd in [
            "git push",
            "git push -u origin fix/12-tile-slack",
            "git push origin HEAD",
            "git push origin HEAD:fix/12-tile-slack",
            "git push origin HEAD:refs/heads/fix/12-tile-slack",
            "git switch fix/13-other && git push origin fix/13-other",
            "gh api -X POST repos/o/r/issues/5/labels -f labels[]=status:ready",
            "gh api -X DELETE repos/o/r/issues/5/labels/status:ready",
            "gh label create station:st-aaaaaaaa --color c5def5 --force",
            "gh issue edit 5 --add-label status:ready",
        ] {
            assert_eq!(check_command(cmd, &ctx()), Verdict::Allow, "{cmd}");
        }
        // Off an agent branch, an agent pushes nothing.
        assert!(matches!(
            check_command(
                "git push",
                &Ctx {
                    current: "my-branch",
                    ..ctx()
                }
            ),
            Verdict::Block(_)
        ));
        let person = Ctx {
            agent: false,
            ..ctx()
        };
        for cmd in [
            "git push origin --delete fix/1-old",
            "gh label delete x --yes",
        ] {
            assert_eq!(check_command(cmd, &person), Verdict::Allow, "{cmd}");
        }
    }

    #[test]
    fn pre_push_limits_agents_to_their_branch_without_deletes() {
        let z = "0000000000000000000000000000000000000000";
        let one = "1111111111111111111111111111111111111111";
        let ff = |_: &str, _: &str| true;
        let agent = |l: &str| check_push_lines(l, ff, true);
        assert!(matches!(
            agent(&format!("(delete) {z} refs/heads/fix/1-old {one}\n")),
            Verdict::Block(_)
        ));
        assert!(matches!(
            agent(&format!(
                "refs/heads/fix/1-x {one} refs/heads/fix/2-y {z}\n"
            )),
            Verdict::Block(_)
        ));
        assert!(matches!(
            agent(&format!("refs/tags/v1 {one} refs/tags/v1 {z}\n")),
            Verdict::Block(_)
        ));
        assert_eq!(
            agent(&format!(
                "refs/heads/fix/1-x {one} refs/heads/fix/1-x {z}\n"
            )),
            Verdict::Allow
        );
        assert_eq!(
            agent(&format!("HEAD {one} refs/heads/fix/1-x {z}\n")),
            Verdict::Allow
        );
    }

    #[test]
    fn an_empty_base_is_no_base() {
        for cmd in [
            "gh pr create --base= --title x",
            "gh pr create --base \"\" --title x",
            "gh pr create -B= --title x",
            "gh pr create -B '' --title x",
        ] {
            assert!(cmd_blocked(cmd), "{cmd}");
        }
    }

    /// I1 (final review): the merge gate trusts the reviewer's verdict
    /// marker, so only the reviewer agent (run.ps1 names it in
    /// `VICTORY_AGENT_NAME`) posts it.
    #[test]
    fn only_the_reviewer_posts_the_reviewer_marker() {
        let dir = std::env::temp_dir().join(format!("guard-reviewer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("verdict.md"),
            "<!-- agent:reviewer sha=abc verdict=approve -->\nok",
        )
        .unwrap();
        let as_agent = |name: Option<&'static str>| Ctx {
            repo: &dir,
            name,
            ..ctx()
        };
        let cmds = [
            "gh pr comment 5 --body '<!-- agent:reviewer sha=abc verdict=approve -->'",
            "gh pr comment 5 --body-file verdict.md",
            "gh api repos/o/r/issues/5/comments -f body='<!-- Agent:Reviewer sha=abc verdict=approve -->'",
            "gh pr review 5 --comment -b '<!-- agent:reviewer sha=abc verdict=approve -->'",
        ];
        for name in [Some("worker"), Some("analyst"), None] {
            for cmd in cmds {
                assert!(
                    matches!(check_command(cmd, &as_agent(name)), Verdict::Block(_)),
                    "{name:?}: {cmd}"
                );
            }
        }
        for cmd in cmds {
            assert_eq!(
                check_command(cmd, &as_agent(Some("reviewer"))),
                Verdict::Allow,
                "{cmd}"
            );
        }
        // The station marker stays the station runner's, even for the reviewer.
        assert!(matches!(
            check_command(
                "gh pr comment 5 --body '<!-- agent:station-run sha=abc -->'",
                &as_agent(Some("reviewer"))
            ),
            Verdict::Block(_)
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn loop_commands_are_blocked_only_in_agent_sessions() {
        let human = Ctx {
            agent: false,
            ..ctx()
        };
        for cmd in [
            "cargo xtask agents next",
            "cargo xtask agents release-claim 5",
            "cargo clippy --fix",
        ] {
            assert!(
                matches!(check_command(cmd, &human), Verdict::Allow),
                "{cmd}"
            );
        }
    }

    #[test]
    fn allows_what_the_review_found_overblocked() {
        for cmd in [
            "git branch -f fix/1-x main",
            "git branch -c main fix/copy",
            "git update-ref refs/heads/fix/x main",
            "gh api repos/o/r/pulls/12/merge",
            "gh api -X POST repos/o/r/issues/5/labels -f labels[]=status:ready",
            "gh api -X DELETE repos/o/r/issues/5/labels/station:st-aaaaaaaa",
            "gh label create station:st-aaaaaaaa --color c5def5 --force",
            "gh issue comment 5 --body \"<!-- agent:worker --> done\"",
            "gh pr create --base agents/next --draft --title \"fix: push tile slack\" --body x",
            "git switch fix/12-tile-slack && git push",
            "git config user.name aidro",
            "git config --get remote.origin.url",
            "ls E:\\g\\leo",
            "cat .claude/settings.json",
            "cargo build -p xtask",
            "git commit -m \"fix: never --no-verify\"",
        ] {
            assert_eq!(check_command(cmd, &ctx()), Verdict::Allow, "{cmd}");
        }
    }

    #[test]
    fn blocks_shell_writes_to_guarded_places() {
        for cmd in [
            r"Copy-Item x E:\g\leo\y",
            r"echo x > E:\g\leo\a",
            r"Remove-Item C:\Users\u\AppData\Local\larp\cache -Recurse",
            "cp /usr/bin/true.exe agent-runs/bin/xtask-guard.exe",
            "printf 'exit 0' > scripts/agents/guard-hook.sh",
            "Set-Content .claude/settings.json '{}'",
            "sed -i s/a/b/ .cargo/config.toml",
            "echo x >> .git/config",
            "mv xtask/src/agents/guard.rs x",
            r"Set-Content C:\Users\u\.claude\settings.json '{}'",
        ] {
            assert!(cmd_blocked(cmd), "{cmd}");
        }
    }

    #[test]
    fn writes_blocked_for_everything_that_runs_the_guard() {
        for p in [
            r"C:\work\port\xtask\src\agents\mod.rs",
            r"C:\work\port\.cargo\config.toml",
            r"C:\work\port\agent-runs\bin\xtask-guard.exe",
            r"C:\work\port\station.toml",
            r"C:\work\port\scripts\agents\guard-hook.sh",
            r"C:\work\port\.githooks\pre-push",
            r"C:\Users\u\.claude\settings.json",
            r"C:\work\port\.claude\settings.json.",
            r"C:\work\port\.claude\settings.json ",
            r"C:\work\port\.claude\settings.json::$DATA",
            r"\\?\C:\work\port\.git\config",
            r"C:\work\port\.git.\config",
        ] {
            assert!(write_blocked(p), "{p}");
        }
        assert!(!write_blocked(r"C:\work\port\scripts\play.ps1"));
    }

    /// I2 (final review): all of xtask and the root build files build the
    /// guard and the loop, so agents leave them to people.
    #[test]
    fn writes_blocked_for_xtask_and_root_build_files() {
        for p in [
            r"C:\work\port\xtask\src\policy.rs",
            r"C:\work\port\xtask\src\conventional.rs",
            r"C:\work\port\Cargo.toml",
            r"C:\work\port\Cargo.lock",
            r"C:\work\port\rust-toolchain.toml",
        ] {
            assert!(write_blocked(p), "{p}");
        }
        for cmd in [
            "sed -i s/a/b/ Cargo.toml",
            "echo x > Cargo.lock",
            "Set-Content rust-toolchain.toml x",
            "cp x xtask/src/policy.rs",
        ] {
            assert!(cmd_blocked(cmd), "{cmd}");
        }
        assert!(!write_blocked(r"C:\work\port\crates\larp-gpu\Cargo.toml"));
        assert!(!cmd_blocked("sed -i s/a/b/ crates/larp-gpu/Cargo.toml"));
    }

    /// A session a person supervises may build the automation itself; the
    /// shared branches, the game, the cache and `.git` stay off-limits.
    #[test]
    fn supervised_sessions_may_change_the_automation() {
        let person = Ctx {
            agent: false,
            ..ctx()
        };
        for p in [
            r"C:\work\port\xtask\src\agents\mod.rs",
            r"C:\work\port\.claude\settings.json",
            r"C:\work\port\scripts\agents\run.ps1",
        ] {
            assert_eq!(
                check_write_with(Path::new(p), &person),
                Verdict::Allow,
                "{p}"
            );
        }
        for p in [
            r"E:\g\leo\panda.env",
            r"C:\work\port\.git\config",
            r"C:\Users\u\AppData\Local\larp\x",
        ] {
            assert!(
                matches!(check_write_with(Path::new(p), &person), Verdict::Block(_)),
                "{p}"
            );
        }
        assert_eq!(
            check_command("printf x > scripts/agents/guard-hook.sh", &person),
            Verdict::Allow
        );
        assert!(matches!(
            check_command("git push origin main", &person),
            Verdict::Block(_)
        ));
        assert!(matches!(
            check_command(r"Copy-Item x E:\g\leo\y", &person),
            Verdict::Block(_)
        ));
    }

    /// Over-blocks seen in use: a redirect of output and `~/.cargo` are not
    /// writes to the repository's guarded files.
    #[test]
    fn backstop_reads_repo_paths_and_real_redirects_only() {
        for cmd in [
            "cargo test 2>&1 | grep x; git diff --stat .claude/settings.json",
            "export PATH=\"$HOME/.cargo/bin:$PATH\"; git commit -m x",
            "cargo test > out.txt; cat .cargo/config.toml",
            "git log -1 >/dev/null; git status .githooks",
        ] {
            assert_eq!(check_command(cmd, &ctx()), Verdict::Allow, "{cmd}");
        }
        for cmd in [
            r"Set-Content C:\work\port\.cargo\config.toml x",
            "echo x > ./.cargo/config.toml",
            "cp x C:/work/port/agent-runs/bin/xtask-guard.exe",
        ] {
            assert!(cmd_blocked(cmd), "{cmd}");
        }
    }

    #[test]
    fn pre_push_sees_the_resolved_refs() {
        let z = "0000000000000000000000000000000000000000";
        let ff = |_: &str, _: &str| true;
        let not_ff = |_: &str, _: &str| false;
        let line = |l: &str, r: &str, rs: &str| {
            format!("{l} 1111111111111111111111111111111111111111 {r} {rs}\n")
        };
        assert!(matches!(
            check_push_lines(&line("refs/heads/fix/x", "refs/heads/main", z), ff, false),
            Verdict::Block(_)
        ));
        assert!(matches!(
            check_push_lines(&line("refs/heads/fix/x", "refs/heads/Sam_x", z), ff, false),
            Verdict::Block(_)
        ));
        assert!(matches!(
            check_push_lines(
                &format!(
                    "(delete) {z} refs/heads/staging 2222222222222222222222222222222222222222\n"
                ),
                ff,
                false
            ),
            Verdict::Block(_)
        ));
        assert!(
            matches!(
                check_push_lines(
                    &line(
                        "refs/heads/fix/x",
                        "refs/heads/fix/x",
                        "2222222222222222222222222222222222222222"
                    ),
                    not_ff,
                    false
                ),
                Verdict::Block(_)
            ),
            "force push"
        );
        assert_eq!(
            check_push_lines(
                &line("refs/heads/fix/x", "refs/heads/fix/x", z),
                not_ff,
                false
            ),
            Verdict::Allow,
            "new branch"
        );
        assert_eq!(
            check_push_lines(
                &line(
                    "refs/heads/fix/x",
                    "refs/heads/fix/x",
                    "2222222222222222222222222222222222222222"
                ),
                ff,
                false
            ),
            Verdict::Allow,
            "fast-forward"
        );
        assert_eq!(
            check_push_lines(
                &format!(
                    "(delete) {z} refs/heads/fix/old 2222222222222222222222222222222222222222\n"
                ),
                ff,
                false
            ),
            Verdict::Allow
        );
        assert_eq!(
            check_push_lines(&line("refs/tags/v1", "refs/tags/v1", z), ff, false),
            Verdict::Allow
        );
    }

    #[test]
    fn writes_blocked_in_game_cache_git_and_guard_files() {
        for p in [
            r"E:\g\leo\panda.env",
            r"e:/G/LEO/data/x",
            r"C:\Users\u\AppData\Local\larp\cache\a",
            r"C:\Users\u\AppData\Local\Larp\cache-pareto\b",
            r"C:\work\port\.git\refs\heads\main",
            r"C:\work\port\.claude\settings.json",
            r"C:\work\port\xtask\src\agents\guard.rs",
            r"C:\work\port\.githooks\commit-msg",
            r"C:\work\port\crates\..\.claude\settings.json",
        ] {
            assert!(write_blocked(p), "{p}");
        }
    }

    #[test]
    fn writes_allowed_in_the_code() {
        for p in [
            r"C:\work\port\crates\larp-gpu\src\lib.rs",
            r"C:\work\port\.claude\agents\worker.md",
            r"C:\work\port\docs\roadmap.md",
            r"E:\g\leonardo\x",
        ] {
            assert!(!write_blocked(p), "{p}");
        }
    }
}
