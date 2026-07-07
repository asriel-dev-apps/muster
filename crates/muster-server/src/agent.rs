//! Agent detection: output heuristics (agents.toml profiles), process-name
//! detection, semantic report priority window, quiet-timeout fallback, and
//! the done/blocked "unread" queues used by `jump_next_done` et al.
//!
//! Detection is layered by priority: an explicit semantic report always
//! wins and temporarily suppresses output heuristics for that pane; output
//! heuristics run next for panes with a detected agent process; a
//! quiet-output timeout is the last-resort fallback from Working to Done.
//! Pure/testable pieces (regex classification, ANSI stripping, the `ps`
//! output parser, the quiet-timeout predicate, and the done/blocked queues)
//! are kept free of PTY/socket state so they can be unit tested directly.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use muster_core::{AgentInfo, AgentKind, AgentState, PaneId};
use regex::Regex;
use serde::Deserialize;

/// How many recent raw output bytes are retained per pane for heuristic
/// matching (post ANSI-strip text is derived from this on demand).
const RECENT_BUFFER_CAP: usize = 4096;
/// How long a semantic report suppresses output heuristics for the same
/// pane, so a stale heuristic match doesn't immediately override a fresh
/// explicit status report.
const SEMANTIC_WINDOW: Duration = Duration::from_secs(30);

const BUILTIN_TOML: &str = include_str!("../agents/builtin.toml");

fn default_quiet_ms() -> u64 {
    15_000
}

#[derive(Debug, Default, Deserialize)]
struct RawAgentsConfig {
    #[serde(default)]
    profiles: BTreeMap<String, RawProfile>,
    #[serde(default)]
    fallback: Option<RawFallback>,
}

#[derive(Debug, Default, Clone, Deserialize)]
struct RawProfile {
    #[serde(default)]
    process_names: Vec<String>,
    #[serde(default)]
    working: Vec<String>,
    #[serde(default)]
    blocked: Vec<String>,
    #[serde(default)]
    done: Vec<String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct RawFallback {
    #[serde(default = "default_quiet_ms")]
    quiet_working_to_done_ms: u64,
}

/// A compiled agents.toml profile (one `[profiles.<name>]` entry).
#[derive(Debug, Clone)]
pub struct CompiledProfile {
    pub kind: AgentKind,
    pub process_names: Vec<String>,
    pub working: Vec<Regex>,
    pub blocked: Vec<Regex>,
    pub done: Vec<Regex>,
}

/// Fully merged + compiled agent detection configuration (builtin +
/// `~/.config/muster/agents.toml` override).
#[derive(Debug)]
pub struct AgentProfiles {
    pub profiles: BTreeMap<String, CompiledProfile>,
    pub quiet_working_to_done_ms: u64,
}

/// Resolves the user override path for agents.toml, mirroring
/// muster-keys::config_path (env override for tests, then XDG, then HOME).
pub fn agents_config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("MUSTER_AGENTS_CONFIG") {
        return Some(PathBuf::from(path));
    }
    if let Some(config_home) = std::env::var_os("XDG_CONFIG_HOME") {
        return Some(
            PathBuf::from(config_home)
                .join("muster")
                .join("agents.toml"),
        );
    }
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join(".config")
            .join("muster")
            .join("agents.toml")
    })
}

/// Loads the builtin profiles and merges the user override file (if any),
/// returning the compiled config plus any non-fatal warnings (invalid regex
/// entries are skipped individually rather than failing the whole profile).
pub fn load_agent_profiles() -> (AgentProfiles, Vec<String>) {
    let mut warnings = Vec::new();
    let mut raw = parse_raw_config(BUILTIN_TOML, "<builtin>", &mut warnings);

    if let Some(path) = agents_config_path() {
        match std::fs::read_to_string(&path) {
            Ok(contents) => {
                let overrides =
                    parse_raw_config(&contents, &path.display().to_string(), &mut warnings);
                merge_raw(&mut raw, overrides);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => warnings.push(format!("failed to read {}: {error}", path.display())),
        }
    }

    (compile_profiles(raw, &mut warnings), warnings)
}

fn parse_raw_config(contents: &str, source: &str, warnings: &mut Vec<String>) -> RawAgentsConfig {
    match toml::from_str(contents) {
        Ok(config) => config,
        Err(error) => {
            warnings.push(format!("failed to parse agents config {source}: {error}"));
            RawAgentsConfig::default()
        }
    }
}

fn merge_raw(base: &mut RawAgentsConfig, overrides: RawAgentsConfig) {
    for (name, profile) in overrides.profiles {
        base.profiles.insert(name, profile);
    }
    if let Some(fallback) = overrides.fallback {
        base.fallback = Some(fallback);
    }
}

fn compile_profiles(raw: RawAgentsConfig, warnings: &mut Vec<String>) -> AgentProfiles {
    let mut profiles = BTreeMap::new();
    for (name, raw_profile) in raw.profiles {
        let working = compile_patterns(&name, "working", &raw_profile.working, warnings);
        let blocked = compile_patterns(&name, "blocked", &raw_profile.blocked, warnings);
        let done = compile_patterns(&name, "done", &raw_profile.done, warnings);
        let kind = kind_for_profile(&name);
        profiles.insert(
            name,
            CompiledProfile {
                kind,
                process_names: raw_profile.process_names,
                working,
                blocked,
                done,
            },
        );
    }
    let quiet_working_to_done_ms = raw
        .fallback
        .map(|fallback| fallback.quiet_working_to_done_ms)
        .unwrap_or_else(default_quiet_ms);
    AgentProfiles {
        profiles,
        quiet_working_to_done_ms,
    }
}

fn compile_patterns(
    profile: &str,
    field: &str,
    patterns: &[String],
    warnings: &mut Vec<String>,
) -> Vec<Regex> {
    patterns
        .iter()
        .filter_map(|pattern| match Regex::new(pattern) {
            Ok(regex) => Some(regex),
            Err(error) => {
                warnings.push(format!(
                    "invalid regex profiles.{profile}.{field} `{pattern}`: {error}"
                ));
                None
            }
        })
        .collect()
}

fn kind_for_profile(name: &str) -> AgentKind {
    match name {
        "claude" => AgentKind::Claude,
        "codex" => AgentKind::Codex,
        other => AgentKind::Custom(other.to_string()),
    }
}

fn profile_name_for_kind(kind: &AgentKind) -> Option<String> {
    match kind {
        AgentKind::Claude => Some("claude".to_string()),
        AgentKind::Codex => Some("codex".to_string()),
        AgentKind::Custom(name) => Some(name.clone()),
        AgentKind::Shell | AgentKind::Unknown => None,
    }
}

/// Strips ANSI escape sequences (CSI, OSC, and two-character escapes) from
/// `input`, keeping printable text intact. Used before running heuristic
/// regexes against recent pane output.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            // Charset designation, e.g. `ESC ( B`: a 3-byte sequence
            // (intermediate + final byte) rather than a plain 2-byte escape.
            Some('(' | ')' | '*' | '+' | '-' | '.' | '/' | '#' | '%') => {
                chars.next();
                chars.next();
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

/// Classifies a stripped output chunk against one profile's patterns.
/// Priority within a chunk: blocked > done > working (matches
/// `AgentState::urgency`), so a single chunk containing both a spinner and a
/// confirmation prompt resolves to `Blocked`.
pub fn classify_chunk(profile: &CompiledProfile, text: &str) -> Option<AgentState> {
    if profile.blocked.iter().any(|re| re.is_match(text)) {
        return Some(AgentState::Blocked);
    }
    if profile.done.iter().any(|re| re.is_match(text)) {
        return Some(AgentState::Done);
    }
    if profile.working.iter().any(|re| re.is_match(text)) {
        return Some(AgentState::Working);
    }
    None
}

/// Heuristic for "the pane looks like it's sitting at a shell prompt" (last
/// non-blank line ends with a common prompt character), used by the
/// quiet-timeout fallback that flips a stalled Working pane to Done once it
/// stops producing output and looks idle again.
pub fn looks_like_prompt(text: &str) -> bool {
    let Some(last_line) = text.lines().rev().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    let trimmed = last_line.trim_end();
    trimmed.ends_with(['$', '#', '%', '>'])
}

/// Pure predicate for the quiet-timeout fallback: has enough quiet time
/// elapsed, and does the tail of recent output look like a shell prompt?
pub fn quiet_fallback_ready(elapsed_ms: u128, quiet_ms: u64, recent_text: &str) -> bool {
    elapsed_ms >= u128::from(quiet_ms) && looks_like_prompt(recent_text)
}

/// Parses `ps -axo pid=,ppid=,comm=` output (no header line) and returns the
/// `comm` of every descendant of `root` (root itself is excluded).
pub fn find_descendants(ps_output: &str, root: u32) -> Vec<String> {
    let mut children: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
    for line in ps_output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(pid) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let comm = fields.collect::<Vec<_>>().join(" ");
        if comm.is_empty() {
            continue;
        }
        children.entry(ppid).or_default().push((pid, comm));
    }

    let mut result = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        let Some(kids) = children.get(&pid) else {
            continue;
        };
        for (child_pid, comm) in kids {
            if visited.insert(*child_pid) {
                result.push(comm.clone());
                stack.push(*child_pid);
            }
        }
    }
    result
}

/// Matches descendant process `comm` names against every profile's
/// `process_names`, returning the first matching profile name + kind.
pub fn detect_agent_kind(
    profiles: &AgentProfiles,
    descendants: &[String],
) -> Option<(String, AgentKind)> {
    for comm in descendants {
        let base = Path::new(comm)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(comm.as_str());
        for (name, profile) in &profiles.profiles {
            if profile
                .process_names
                .iter()
                .any(|candidate| candidate == comm || candidate == base)
            {
                return Some((name.clone(), profile.kind.clone()));
            }
        }
    }
    None
}

/// Per-pane agent detection runtime: recent output buffer, current
/// kind/state, and the bookkeeping needed to arbitrate between semantic
/// reports, output heuristics, and the quiet-timeout fallback.
#[derive(Debug)]
pub struct AgentRuntime {
    kind: AgentKind,
    state: AgentState,
    state_since: Instant,
    recent: Vec<u8>,
    semantic_until: Option<Instant>,
    last_output_at: Instant,
    profile_name: Option<String>,
    pub root_pid: Option<u32>,
}

impl AgentRuntime {
    pub fn new(root_pid: Option<u32>) -> Self {
        let now = Instant::now();
        Self {
            kind: AgentKind::Shell,
            state: AgentState::Idle,
            state_since: now,
            recent: Vec::new(),
            semantic_until: None,
            last_output_at: now,
            profile_name: None,
            root_pid,
        }
    }

    pub fn kind(&self) -> &AgentKind {
        &self.kind
    }

    pub fn state(&self) -> AgentState {
        self.state
    }

    pub fn state_elapsed(&self) -> Duration {
        Instant::now().saturating_duration_since(self.state_since)
    }

    pub fn info(&self, now: Instant) -> AgentInfo {
        let since_ms = now.saturating_duration_since(self.state_since).as_millis();
        AgentInfo {
            kind: self.kind.clone(),
            state: self.state,
            since_ms: u64::try_from(since_ms).unwrap_or(u64::MAX),
        }
    }

    fn set_state(&mut self, new_state: AgentState) -> bool {
        if self.state == new_state {
            return false;
        }
        self.state = new_state;
        self.state_since = Instant::now();
        true
    }

    /// Applies a semantic report. Always (re)starts the suppression window
    /// so heuristics stay quiet for a while even if the state didn't change
    /// (e.g. repeated `--state working` reports). Returns the new state if
    /// it actually changed.
    pub fn apply_report(
        &mut self,
        state: AgentState,
        agent_name: Option<String>,
    ) -> Option<AgentState> {
        self.apply_report_with_window(state, agent_name, SEMANTIC_WINDOW)
    }

    /// Same as [`Self::apply_report`] but with an injectable suppression
    /// window, so tests can exercise window expiry without a real 30s sleep.
    pub fn apply_report_with_window(
        &mut self,
        state: AgentState,
        agent_name: Option<String>,
        window: Duration,
    ) -> Option<AgentState> {
        if let Some(name) = agent_name {
            self.kind = kind_for_profile(&name);
            self.profile_name = Some(name);
        }
        self.semantic_until = Some(Instant::now() + window);
        if self.set_state(state) {
            Some(state)
        } else {
            None
        }
    }

    pub fn in_semantic_window(&self) -> bool {
        self.semantic_until
            .is_some_and(|until| Instant::now() < until)
    }

    pub fn note_output(&mut self, bytes: &[u8]) {
        self.recent.extend_from_slice(bytes);
        if self.recent.len() > RECENT_BUFFER_CAP {
            let overflow = self.recent.len() - RECENT_BUFFER_CAP;
            self.recent.drain(0..overflow);
        }
        self.last_output_at = Instant::now();
    }

    pub fn stripped_recent(&self) -> String {
        strip_ansi(&String::from_utf8_lossy(&self.recent))
    }

    /// Output-heuristic detection. No-op (returns `None`) while a semantic
    /// report's suppression window is active, or for panes without a
    /// detected agent (plain Shell/Unknown panes are excluded from
    /// heuristics and stay pinned at Idle).
    pub fn apply_heuristic(&mut self, profiles: &AgentProfiles) -> Option<AgentState> {
        if self.in_semantic_window() {
            return None;
        }
        if matches!(self.kind, AgentKind::Shell | AgentKind::Unknown) {
            return None;
        }
        let profile_name = self
            .profile_name
            .clone()
            .or_else(|| profile_name_for_kind(&self.kind))?;
        let profile = profiles.profiles.get(&profile_name)?;
        let text = self.stripped_recent();
        let detected = classify_chunk(profile, &text)?;
        if self.set_state(detected) {
            Some(detected)
        } else {
            None
        }
    }

    /// Quiet-timeout fallback: Working -> Done after `quiet_ms` of no output
    /// once the pane's tail looks like a shell prompt again.
    pub fn apply_quiet_fallback(&mut self, quiet_ms: u64) -> Option<AgentState> {
        if self.in_semantic_window() {
            return None;
        }
        if self.state != AgentState::Working {
            return None;
        }
        if matches!(self.kind, AgentKind::Shell | AgentKind::Unknown) {
            return None;
        }
        let elapsed = Instant::now()
            .saturating_duration_since(self.last_output_at)
            .as_millis();
        if !quiet_fallback_ready(elapsed, quiet_ms, &self.stripped_recent()) {
            return None;
        }
        if self.set_state(AgentState::Done) {
            Some(AgentState::Done)
        } else {
            None
        }
    }

    /// Applies a process-scan result: updates `kind`/`profile_name` when an
    /// agent process is (newly) detected, or transitions Working/Blocked ->
    /// Done when a previously-detected agent process has disappeared (its
    /// exit is treated as the end of that turn).
    pub fn apply_process_kind(
        &mut self,
        detected: Option<(String, AgentKind)>,
    ) -> Option<AgentState> {
        match detected {
            Some((name, kind)) => {
                self.kind = kind;
                self.profile_name = Some(name);
                None
            }
            None => {
                if matches!(
                    self.kind,
                    AgentKind::Claude | AgentKind::Codex | AgentKind::Custom(_)
                ) && matches!(self.state, AgentState::Working | AgentState::Blocked)
                    && self.set_state(AgentState::Done)
                {
                    return Some(AgentState::Done);
                }
                None
            }
        }
    }
}

/// Unread-completion tracking for the "jump to the oldest done/blocked
/// pane" navigation: a `done_queue` and `blocked_queue` of panes whose
/// transition into that state hasn't yet been acknowledged by the user
/// focusing them. Kept free of `SessionManager` state so it can be unit
/// tested directly.
#[derive(Debug, Default)]
pub struct AgentQueues {
    pub done: VecDeque<PaneId>,
    pub blocked: VecDeque<PaneId>,
}

impl AgentQueues {
    /// Enqueues/dequeues `pane` based on a state transition. Idempotent: a
    /// pane already queued for the same terminal state is not duplicated.
    pub fn note_transition(&mut self, pane: PaneId, before: AgentState, after: AgentState) {
        if before == after {
            return;
        }
        if before == AgentState::Done && after != AgentState::Done {
            self.done.retain(|candidate| *candidate != pane);
        }
        if after == AgentState::Done && before != AgentState::Done && !self.done.contains(&pane) {
            self.done.push_back(pane);
        }
        if before == AgentState::Blocked && after != AgentState::Blocked {
            self.blocked.retain(|candidate| *candidate != pane);
        }
        if after == AgentState::Blocked
            && before != AgentState::Blocked
            && !self.blocked.contains(&pane)
        {
            self.blocked.push_back(pane);
        }
    }

    /// Removes `pane` from both queues (it has been "read" because focus
    /// just landed on it).
    pub fn dequeue_focused(&mut self, pane: PaneId) {
        self.done.retain(|candidate| *candidate != pane);
        self.blocked.retain(|candidate| *candidate != pane);
    }

    /// Removes `pane` from both queues entirely (pane closed/exited).
    pub fn remove_pane(&mut self, pane: PaneId) {
        self.dequeue_focused(pane);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_profile() -> CompiledProfile {
        CompiledProfile {
            kind: AgentKind::Claude,
            process_names: vec!["claude".to_string()],
            working: vec![
                Regex::new(r"(?i)esc to interrupt").expect("valid regex"),
                Regex::new(r"[⠁⠂⠄⡀⢀⠠⠐⠈]").expect("valid regex"),
            ],
            blocked: vec![Regex::new(r"❯\s*1\.\s*Yes").expect("valid regex")],
            done: vec![],
        }
    }

    #[test]
    fn strip_ansi_removes_csi_osc_and_two_char_escapes() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(strip_ansi("before\x1b]0;title\x07after"), "beforeafter");
        assert_eq!(strip_ansi("a\x1b(Bb"), "ab");
        assert_eq!(strip_ansi("plain text"), "plain text");
    }

    #[test]
    fn classify_chunk_detects_spinner_as_working() {
        let profile = claude_profile();
        let text = strip_ansi("\x1b[2K\x1b[1G⠁ esc to interrupt");
        assert_eq!(classify_chunk(&profile, &text), Some(AgentState::Working));
    }

    #[test]
    fn classify_chunk_detects_confirmation_prompt_as_blocked() {
        let profile = claude_profile();
        let text = "Do you want to proceed?\n❯ 1. Yes\n  2. No";
        assert_eq!(classify_chunk(&profile, text), Some(AgentState::Blocked));
    }

    #[test]
    fn classify_chunk_prefers_blocked_over_working_in_same_chunk() {
        let profile = claude_profile();
        let text = "⠁ esc to interrupt\n❯ 1. Yes";
        assert_eq!(classify_chunk(&profile, text), Some(AgentState::Blocked));
    }

    #[test]
    fn classify_chunk_returns_none_without_a_match() {
        let profile = claude_profile();
        assert_eq!(classify_chunk(&profile, "hello world"), None);
    }

    #[test]
    fn looks_like_prompt_matches_common_shell_prompts() {
        assert!(looks_like_prompt("~/project $"));
        assert!(looks_like_prompt("root@host#"));
        assert!(looks_like_prompt("output\nmore\n> "));
        assert!(!looks_like_prompt("still working..."));
        assert!(!looks_like_prompt(""));
    }

    #[test]
    fn quiet_fallback_ready_requires_elapsed_and_prompt_text() {
        assert!(quiet_fallback_ready(16_000, 15_000, "done\n$ "));
        assert!(!quiet_fallback_ready(10_000, 15_000, "done\n$ "));
        assert!(!quiet_fallback_ready(
            16_000,
            15_000,
            "still streaming output"
        ));
    }

    #[test]
    fn find_descendants_walks_process_tree_from_root() {
        let ps_output = "\
              1     0 launchd
            100     1 login
            200   100 zsh
            250   200 node
            260   250 claude
            999     1 unrelated
        ";
        let mut descendants = find_descendants(ps_output, 200);
        descendants.sort();
        assert_eq!(descendants, vec!["claude".to_string(), "node".to_string()]);
        assert!(find_descendants(ps_output, 999).is_empty());
    }

    #[test]
    fn find_descendants_ignores_malformed_lines() {
        let ps_output = "not a valid line\n  1   0  launchd\n";
        assert!(find_descendants(ps_output, 1).is_empty());
    }

    #[test]
    fn detect_agent_kind_matches_process_name() {
        let mut profiles = BTreeMap::new();
        profiles.insert("claude".to_string(), claude_profile());
        let config = AgentProfiles {
            profiles,
            quiet_working_to_done_ms: 15_000,
        };
        let descendants = vec!["node".to_string(), "claude".to_string()];
        assert_eq!(
            detect_agent_kind(&config, &descendants),
            Some(("claude".to_string(), AgentKind::Claude))
        );
        assert_eq!(detect_agent_kind(&config, &["bash".to_string()]), None);
    }

    #[test]
    fn agent_runtime_report_takes_priority_over_heuristics() {
        let mut profiles_map = BTreeMap::new();
        profiles_map.insert("claude".to_string(), claude_profile());
        let profiles = AgentProfiles {
            profiles: profiles_map,
            quiet_working_to_done_ms: 15_000,
        };

        let mut runtime = AgentRuntime::new(None);
        runtime.apply_process_kind(Some(("claude".to_string(), AgentKind::Claude)));
        runtime.note_output(b"\xe2\x9d\xaf 1. Yes"); // would classify as Blocked via heuristics

        let changed = runtime.apply_report_with_window(
            AgentState::Working,
            Some("claude".to_string()),
            Duration::from_millis(30),
        );
        assert_eq!(changed, Some(AgentState::Working));
        assert!(runtime.in_semantic_window());
        // Heuristics stay suppressed while the report's window is active,
        // even though the buffered output would otherwise flip to Blocked.
        assert_eq!(runtime.apply_heuristic(&profiles), None);
        assert_eq!(runtime.state(), AgentState::Working);

        std::thread::sleep(Duration::from_millis(60));
        assert!(!runtime.in_semantic_window());
        assert_eq!(
            runtime.apply_heuristic(&profiles),
            Some(AgentState::Blocked)
        );
    }

    #[test]
    fn agent_runtime_process_exit_marks_working_pane_done() {
        let mut runtime = AgentRuntime::new(None);
        runtime.apply_process_kind(Some(("claude".to_string(), AgentKind::Claude)));
        runtime.apply_report_with_window(AgentState::Working, None, Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(5));

        assert_eq!(runtime.apply_process_kind(None), Some(AgentState::Done));
        assert_eq!(runtime.state(), AgentState::Done);
    }

    #[test]
    fn agent_runtime_heuristics_are_disabled_for_shell_panes() {
        let mut profiles_map = BTreeMap::new();
        profiles_map.insert("claude".to_string(), claude_profile());
        let profiles = AgentProfiles {
            profiles: profiles_map,
            quiet_working_to_done_ms: 15_000,
        };
        let mut runtime = AgentRuntime::new(None);
        runtime.note_output(b"\xe2\x9d\xaf 1. Yes");
        assert_eq!(runtime.apply_heuristic(&profiles), None);
        assert_eq!(runtime.state(), AgentState::Idle);
    }

    #[test]
    fn queue_enqueues_on_transition_to_done_and_blocked() {
        let mut queues = AgentQueues::default();
        queues.note_transition(PaneId::new(1), AgentState::Working, AgentState::Done);
        queues.note_transition(PaneId::new(2), AgentState::Working, AgentState::Blocked);
        assert_eq!(queues.done, VecDeque::from([PaneId::new(1)]));
        assert_eq!(queues.blocked, VecDeque::from([PaneId::new(2)]));
    }

    #[test]
    fn queue_does_not_duplicate_enqueue() {
        let mut queues = AgentQueues::default();
        queues.note_transition(PaneId::new(1), AgentState::Working, AgentState::Done);
        queues.note_transition(PaneId::new(1), AgentState::Done, AgentState::Done);
        assert_eq!(queues.done.len(), 1);
    }

    #[test]
    fn queue_removes_pane_on_transition_away_and_on_focus_dequeue() {
        let mut queues = AgentQueues::default();
        queues.note_transition(PaneId::new(1), AgentState::Working, AgentState::Done);
        queues.note_transition(PaneId::new(1), AgentState::Done, AgentState::Working);
        assert!(queues.done.is_empty());

        queues.note_transition(PaneId::new(2), AgentState::Working, AgentState::Blocked);
        queues.dequeue_focused(PaneId::new(2));
        assert!(queues.blocked.is_empty());
    }

    #[test]
    fn queue_remove_pane_clears_both_queues() {
        let mut queues = AgentQueues::default();
        queues.note_transition(PaneId::new(3), AgentState::Working, AgentState::Done);
        queues.note_transition(PaneId::new(3), AgentState::Working, AgentState::Blocked);
        queues.remove_pane(PaneId::new(3));
        assert!(queues.done.is_empty());
        assert!(queues.blocked.is_empty());
    }

    #[test]
    fn builtin_toml_parses_and_compiles_without_warnings() {
        let mut warnings = Vec::new();
        let raw = parse_raw_config(BUILTIN_TOML, "<builtin>", &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
        let profiles = compile_profiles(raw, &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(profiles.profiles.contains_key("claude"));
        assert!(profiles.profiles.contains_key("codex"));
        assert_eq!(profiles.quiet_working_to_done_ms, 15_000);
    }

    #[test]
    fn invalid_regex_is_skipped_with_a_warning_not_a_failure() {
        let mut warnings = Vec::new();
        let mut raw_profile = RawProfile::default();
        raw_profile.working.push("[".to_string());
        raw_profile.working.push("ok".to_string());
        let working = compile_patterns("test", "working", &raw_profile.working, &mut warnings);
        assert_eq!(working.len(), 1);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("profiles.test.working"));
    }

    #[test]
    fn merge_raw_overrides_profiles_and_fallback() {
        let mut base = RawAgentsConfig {
            profiles: BTreeMap::from([("claude".to_string(), claude_raw_profile())]),
            fallback: Some(RawFallback {
                quiet_working_to_done_ms: 15_000,
            }),
        };
        let overrides = RawAgentsConfig {
            profiles: BTreeMap::from([("mine".to_string(), RawProfile::default())]),
            fallback: Some(RawFallback {
                quiet_working_to_done_ms: 5_000,
            }),
        };
        merge_raw(&mut base, overrides);
        assert!(base.profiles.contains_key("claude"));
        assert!(base.profiles.contains_key("mine"));
        assert_eq!(
            base.fallback.expect("fallback").quiet_working_to_done_ms,
            5_000
        );
    }

    fn claude_raw_profile() -> RawProfile {
        RawProfile {
            process_names: vec!["claude".to_string()],
            working: vec![],
            blocked: vec![],
            done: vec![],
        }
    }
}
