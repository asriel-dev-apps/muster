use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use thiserror::Error;
use toml::Value;

const DEFAULT_PREFIX_TIMEOUT_MS: u64 = 500;
const DEFAULT_MIN_WORKING_SECS: u64 = 10;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Mode {
    Normal,
    Copy,
    Resize,
    Diff,
}

impl Mode {
    fn config_name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Copy => "copy",
            Self::Resize => "resize",
            Self::Diff => "diff",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Up => "up",
            Self::Down => "down",
        }
    }
}

impl FromStr for Direction {
    type Err = ActionParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "up" => Ok(Self::Up),
            "down" => Ok(Self::Down),
            other => Err(ActionParseError::InvalidDirection(other.to_string())),
        }
    }
}

impl Serialize for Direction {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Direction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Mods {
    pub const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
    };

    pub const CTRL: Self = Self {
        ctrl: true,
        alt: false,
        shift: false,
    };

    pub const ALT: Self = Self {
        ctrl: false,
        alt: true,
        shift: false,
    };

    pub const SHIFT: Self = Self {
        ctrl: false,
        alt: false,
        shift: true,
    };
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Key {
    Char(char),
    F(u8),
    Enter,
    Esc,
    Tab,
    Backspace,
    Space,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
}

impl Key {
    fn display_name(self) -> String {
        match self {
            Self::Char(ch) => ch.to_string(),
            Self::F(n) => format!("f{n}"),
            Self::Enter => "enter".to_string(),
            Self::Esc => "esc".to_string(),
            Self::Tab => "tab".to_string(),
            Self::Backspace => "backspace".to_string(),
            Self::Space => "space".to_string(),
            Self::Up => "up".to_string(),
            Self::Down => "down".to_string(),
            Self::Left => "left".to_string(),
            Self::Right => "right".to_string(),
            Self::Home => "home".to_string(),
            Self::End => "end".to_string(),
            Self::PageUp => "pageup".to_string(),
            Self::PageDown => "pagedown".to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct KeyChord {
    pub prefix: bool,
    pub mods: Mods,
    pub key: Key,
}

impl KeyChord {
    pub const fn new(key: Key) -> Self {
        Self {
            prefix: false,
            mods: Mods::NONE,
            key,
        }
    }

    pub const fn with_mods(key: Key, mods: Mods) -> Self {
        Self {
            prefix: false,
            mods,
            key,
        }
    }

    pub const fn with_prefix(mut self) -> Self {
        self.prefix = true;
        self
    }

    fn without_prefix(mut self) -> Self {
        self.prefix = false;
        self
    }
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.prefix {
            f.write_str("prefix ")?;
        }
        let mut wrote_mod = false;
        for (enabled, name) in [
            (self.mods.ctrl, "ctrl"),
            (self.mods.alt, "alt"),
            (self.mods.shift, "shift"),
        ] {
            if enabled {
                if wrote_mod {
                    f.write_str("+")?;
                }
                f.write_str(name)?;
                wrote_mod = true;
            }
        }
        if wrote_mod {
            f.write_str("+")?;
        }
        f.write_str(&self.key.display_name())
    }
}

impl FromStr for KeyChord {
    type Err = KeyParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut rest = value.trim();
        if rest.is_empty() {
            return Err(KeyParseError::Empty);
        }

        let prefix = if let Some(after_prefix) = rest.strip_prefix("prefix ") {
            rest = after_prefix.trim_start();
            if rest.is_empty() {
                return Err(KeyParseError::MissingKey);
            }
            true
        } else {
            false
        };

        let tokens = rest.split('+').collect::<Vec<_>>();
        let Some(key_token) = tokens.last().copied() else {
            return Err(KeyParseError::MissingKey);
        };
        if key_token.is_empty() {
            return Err(KeyParseError::MissingKey);
        }

        let mut mods = Mods::NONE;
        for raw_mod in &tokens[..tokens.len().saturating_sub(1)] {
            let modifier = raw_mod.trim().to_ascii_lowercase();
            match modifier.as_str() {
                "ctrl" => {
                    if mods.ctrl {
                        return Err(KeyParseError::DuplicateModifier("ctrl".to_string()));
                    }
                    mods.ctrl = true;
                }
                "alt" => {
                    if mods.alt {
                        return Err(KeyParseError::DuplicateModifier("alt".to_string()));
                    }
                    mods.alt = true;
                }
                "shift" => {
                    if mods.shift {
                        return Err(KeyParseError::DuplicateModifier("shift".to_string()));
                    }
                    mods.shift = true;
                }
                "" => return Err(KeyParseError::UnknownModifier(raw_mod.to_string())),
                other => return Err(KeyParseError::UnknownModifier(other.to_string())),
            }
        }

        let mut key = parse_key(key_token.trim())?;
        if mods.shift
            && let Key::Char(ch) = key
        {
            key = Key::Char(ch.to_uppercase().next().unwrap_or(ch));
            mods.shift = false;
        }

        Ok(Self { prefix, mods, key })
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum KeyParseError {
    #[error("empty key chord")]
    Empty,
    #[error("missing key")]
    MissingKey,
    #[error("unknown modifier `{0}`")]
    UnknownModifier(String),
    #[error("duplicate modifier `{0}`")]
    DuplicateModifier(String),
    #[error("unknown key `{0}`")]
    UnknownKey(String),
}

fn parse_key(value: &str) -> Result<Key, KeyParseError> {
    let lower = value.to_ascii_lowercase();
    match lower.as_str() {
        "enter" => Ok(Key::Enter),
        "esc" | "escape" => Ok(Key::Esc),
        "tab" => Ok(Key::Tab),
        "backspace" => Ok(Key::Backspace),
        "space" => Ok(Key::Space),
        "up" => Ok(Key::Up),
        "down" => Ok(Key::Down),
        "left" => Ok(Key::Left),
        "right" => Ok(Key::Right),
        "home" => Ok(Key::Home),
        "end" => Ok(Key::End),
        "pageup" | "page_up" => Ok(Key::PageUp),
        "pagedown" | "page_down" => Ok(Key::PageDown),
        _ => {
            if let Some(number) = lower.strip_prefix('f')
                && let Ok(n) = number.parse::<u8>()
                && (1..=12).contains(&n)
            {
                return Ok(Key::F(n));
            }
            let mut chars = value.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => Ok(Key::Char(ch)),
                _ => Err(KeyParseError::UnknownKey(value.to_string())),
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    FocusPane(Direction),
    FocusPaneLast,
    JumpNextDone,
    JumpNextBlocked,
    JumpBack,
    NextTab,
    PrevTab,
    GotoTab(u8),
    NextWorkspace,
    PrevWorkspace,
    SplitH,
    SplitV,
    ClosePane,
    ZoomToggle,
    EnterResizeMode,
    Resize(Direction, u16),
    RotatePanes,
    Detach,
    RenameTab,
    NewTab,
    NewWorkspace,
    KillPane,
    KillServer,
    ToggleSidebar,
    EnterCopyMode,
    OpenDiffView,
    OpenDiffViewStaged,
    ShowKeyHints,
    CommandPrompt,
    SendPrefix,
    CopyMoveLeft,
    CopyMoveRight,
    CopyMoveUp,
    CopyMoveDown,
    CopyWordForward,
    CopyWordBack,
    CopyParagraphPrev,
    CopyParagraphNext,
    CopyLineStart,
    CopyLineEnd,
    CopyTop,
    CopyBottom,
    CopyPageUp,
    CopyPageDown,
    CopySearch,
    CopySearchNext,
    CopySearchPrev,
    CopyStartSelection,
    CopySelection,
    DiffScrollDown,
    DiffScrollUp,
    DiffNextHunk,
    DiffPrevHunk,
    DiffNextFile,
    DiffPrevFile,
    DiffToggleFocus,
    DiffStageHunk,
    DiffDiscardHunk,
    DiffToggleView,
    DiffToggleWatch,
    DiffConfirmYes,
    DiffConfirmNo,
    ExitMode,
}

impl Action {
    pub fn name(&self) -> &'static str {
        match self {
            Self::FocusPane(_) => "focus_pane",
            Self::FocusPaneLast => "focus_pane_last",
            Self::JumpNextDone => "jump_next_done",
            Self::JumpNextBlocked => "jump_next_blocked",
            Self::JumpBack => "jump_back",
            Self::NextTab => "next_tab",
            Self::PrevTab => "prev_tab",
            Self::GotoTab(_) => "goto_tab",
            Self::NextWorkspace => "next_workspace",
            Self::PrevWorkspace => "prev_workspace",
            Self::SplitH => "split_h",
            Self::SplitV => "split_v",
            Self::ClosePane => "close_pane",
            Self::ZoomToggle => "zoom_toggle",
            Self::EnterResizeMode => "enter_resize_mode",
            Self::Resize(_, _) => "resize",
            Self::RotatePanes => "rotate_panes",
            Self::Detach => "detach",
            Self::RenameTab => "rename_tab",
            Self::NewTab => "new_tab",
            Self::NewWorkspace => "new_workspace",
            Self::KillPane => "kill_pane",
            Self::KillServer => "kill_server",
            Self::ToggleSidebar => "toggle_sidebar",
            Self::EnterCopyMode => "enter_copy_mode",
            Self::OpenDiffView => "open_diff_view",
            Self::OpenDiffViewStaged => "open_diff_view_staged",
            Self::ShowKeyHints => "show_key_hints",
            Self::CommandPrompt => "command_prompt",
            Self::SendPrefix => "send_prefix",
            Self::CopyMoveLeft => "copy_move_left",
            Self::CopyMoveRight => "copy_move_right",
            Self::CopyMoveUp => "copy_move_up",
            Self::CopyMoveDown => "copy_move_down",
            Self::CopyWordForward => "copy_word_forward",
            Self::CopyWordBack => "copy_word_back",
            Self::CopyParagraphPrev => "copy_paragraph_prev",
            Self::CopyParagraphNext => "copy_paragraph_next",
            Self::CopyLineStart => "copy_line_start",
            Self::CopyLineEnd => "copy_line_end",
            Self::CopyTop => "copy_top",
            Self::CopyBottom => "copy_bottom",
            Self::CopyPageUp => "copy_page_up",
            Self::CopyPageDown => "copy_page_down",
            Self::CopySearch => "copy_search",
            Self::CopySearchNext => "copy_search_next",
            Self::CopySearchPrev => "copy_search_prev",
            Self::CopyStartSelection => "copy_start_selection",
            Self::CopySelection => "copy_selection",
            Self::DiffScrollDown => "diff_scroll_down",
            Self::DiffScrollUp => "diff_scroll_up",
            Self::DiffNextHunk => "diff_next_hunk",
            Self::DiffPrevHunk => "diff_prev_hunk",
            Self::DiffNextFile => "diff_next_file",
            Self::DiffPrevFile => "diff_prev_file",
            Self::DiffToggleFocus => "diff_toggle_focus",
            Self::DiffStageHunk => "diff_stage_hunk",
            Self::DiffDiscardHunk => "diff_discard_hunk",
            Self::DiffToggleView => "diff_toggle_view",
            Self::DiffToggleWatch => "diff_toggle_watch",
            Self::DiffConfirmYes => "diff_confirm_yes",
            Self::DiffConfirmNo => "diff_confirm_no",
            Self::ExitMode => "exit_mode",
        }
    }

    /// Whether this action is wired up to an effect by the current client/
    /// server (as opposed to merely parseable). Used to warn on config
    /// entries that bind an action muster does not yet implement.
    pub fn is_implemented(&self) -> bool {
        !matches!(
            self,
            Self::FocusPaneLast
                | Self::NextWorkspace
                | Self::PrevWorkspace
                | Self::RotatePanes
                | Self::RenameTab
                | Self::NewWorkspace
                | Self::KillPane
                | Self::OpenDiffView
                | Self::OpenDiffViewStaged
                | Self::CommandPrompt
                | Self::DiffScrollDown
                | Self::DiffScrollUp
                | Self::DiffNextHunk
                | Self::DiffPrevHunk
                | Self::DiffNextFile
                | Self::DiffPrevFile
                | Self::DiffToggleFocus
                | Self::DiffStageHunk
                | Self::DiffDiscardHunk
                | Self::DiffToggleView
                | Self::DiffToggleWatch
                | Self::DiffConfirmYes
                | Self::DiffConfirmNo
        )
    }

    pub fn from_name(name: &str) -> Result<Self, ActionParseError> {
        match name {
            "focus_pane_last" => Ok(Self::FocusPaneLast),
            "jump_next_done" => Ok(Self::JumpNextDone),
            "jump_next_blocked" => Ok(Self::JumpNextBlocked),
            "jump_back" => Ok(Self::JumpBack),
            "next_tab" => Ok(Self::NextTab),
            "prev_tab" => Ok(Self::PrevTab),
            "next_workspace" => Ok(Self::NextWorkspace),
            "prev_workspace" => Ok(Self::PrevWorkspace),
            "split_h" => Ok(Self::SplitH),
            "split_v" => Ok(Self::SplitV),
            "close_pane" => Ok(Self::ClosePane),
            "zoom_toggle" => Ok(Self::ZoomToggle),
            "enter_resize_mode" => Ok(Self::EnterResizeMode),
            "rotate_panes" => Ok(Self::RotatePanes),
            "detach" => Ok(Self::Detach),
            "rename_tab" => Ok(Self::RenameTab),
            "new_tab" => Ok(Self::NewTab),
            "new_workspace" => Ok(Self::NewWorkspace),
            "kill_pane" => Ok(Self::KillPane),
            "kill_server" => Ok(Self::KillServer),
            "toggle_sidebar" => Ok(Self::ToggleSidebar),
            "enter_copy_mode" => Ok(Self::EnterCopyMode),
            "open_diff_view" => Ok(Self::OpenDiffView),
            "open_diff_view_staged" => Ok(Self::OpenDiffViewStaged),
            "show_key_hints" => Ok(Self::ShowKeyHints),
            "command_prompt" => Ok(Self::CommandPrompt),
            "send_prefix" => Ok(Self::SendPrefix),
            "copy_move_left" => Ok(Self::CopyMoveLeft),
            "copy_move_right" => Ok(Self::CopyMoveRight),
            "copy_move_up" => Ok(Self::CopyMoveUp),
            "copy_move_down" => Ok(Self::CopyMoveDown),
            "copy_word_forward" => Ok(Self::CopyWordForward),
            "copy_word_back" => Ok(Self::CopyWordBack),
            "copy_paragraph_prev" => Ok(Self::CopyParagraphPrev),
            "copy_paragraph_next" => Ok(Self::CopyParagraphNext),
            "copy_line_start" => Ok(Self::CopyLineStart),
            "copy_line_end" => Ok(Self::CopyLineEnd),
            "copy_top" => Ok(Self::CopyTop),
            "copy_bottom" => Ok(Self::CopyBottom),
            "copy_page_up" => Ok(Self::CopyPageUp),
            "copy_page_down" => Ok(Self::CopyPageDown),
            "copy_search" => Ok(Self::CopySearch),
            "copy_search_next" => Ok(Self::CopySearchNext),
            "copy_search_prev" => Ok(Self::CopySearchPrev),
            "copy_start_selection" => Ok(Self::CopyStartSelection),
            "copy_selection" => Ok(Self::CopySelection),
            "diff_scroll_down" => Ok(Self::DiffScrollDown),
            "diff_scroll_up" => Ok(Self::DiffScrollUp),
            "diff_next_hunk" => Ok(Self::DiffNextHunk),
            "diff_prev_hunk" => Ok(Self::DiffPrevHunk),
            "diff_next_file" => Ok(Self::DiffNextFile),
            "diff_prev_file" => Ok(Self::DiffPrevFile),
            "diff_toggle_focus" => Ok(Self::DiffToggleFocus),
            "diff_stage_hunk" => Ok(Self::DiffStageHunk),
            "diff_discard_hunk" => Ok(Self::DiffDiscardHunk),
            "diff_toggle_view" => Ok(Self::DiffToggleView),
            "diff_toggle_watch" => Ok(Self::DiffToggleWatch),
            "diff_confirm_yes" => Ok(Self::DiffConfirmYes),
            "diff_confirm_no" => Ok(Self::DiffConfirmNo),
            "exit_mode" => Ok(Self::ExitMode),
            "focus_pane" | "goto_tab" | "resize" => {
                Err(ActionParseError::MissingArguments(name.to_string()))
            }
            other => Err(ActionParseError::UnknownAction(other.to_string())),
        }
    }
}

impl Serialize for Action {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::FocusPane(dir) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("action", self.name())?;
                map.serialize_entry("dir", dir)?;
                map.end()
            }
            Self::GotoTab(index) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("action", self.name())?;
                map.serialize_entry("index", index)?;
                map.end()
            }
            Self::Resize(dir, delta_percent) => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("action", self.name())?;
                map.serialize_entry("dir", dir)?;
                map.serialize_entry("delta_percent", delta_percent)?;
                map.end()
            }
            _ => serializer.serialize_str(self.name()),
        }
    }
}

impl<'de> Deserialize<'de> for Action {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(ActionVisitor)
    }
}

struct ActionVisitor;

impl<'de> Visitor<'de> for ActionVisitor {
    type Value = Action;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a snake_case action string or action table")
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Action::from_name(value).map_err(E::custom)
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.visit_str(&value)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut action = None::<String>;
        let mut dir = None::<Direction>;
        let mut index = None::<u8>;
        let mut delta_percent = None::<u16>;

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "action" => action = Some(map.next_value()?),
                "dir" => dir = Some(map.next_value()?),
                "index" => index = Some(map.next_value()?),
                "delta_percent" | "delta" => delta_percent = Some(map.next_value()?),
                _ => {
                    let _ignored = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        let action = action.ok_or_else(|| de::Error::missing_field("action"))?;
        match action.as_str() {
            "focus_pane" => Ok(Action::FocusPane(
                dir.ok_or_else(|| de::Error::missing_field("dir"))?,
            )),
            "goto_tab" => Ok(Action::GotoTab(
                index.ok_or_else(|| de::Error::missing_field("index"))?,
            )),
            "resize" => Ok(Action::Resize(
                dir.ok_or_else(|| de::Error::missing_field("dir"))?,
                delta_percent.unwrap_or(5),
            )),
            _ => Action::from_name(&action).map_err(de::Error::custom),
        }
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum ActionParseError {
    #[error("unknown action `{0}`")]
    UnknownAction(String),
    #[error("action `{0}` requires table arguments")]
    MissingArguments(String),
    #[error("invalid direction `{0}`")]
    InvalidDirection(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BindTable {
    prefix: KeyChord,
    prefix_timeout_ms: u64,
    normal_direct: BTreeMap<KeyChord, Action>,
    normal_prefixed: BTreeMap<KeyChord, Action>,
    copy: BTreeMap<KeyChord, Action>,
    resize: BTreeMap<KeyChord, Action>,
    diff: BTreeMap<KeyChord, Action>,
}

impl Default for BindTable {
    fn default() -> Self {
        Self::with_prefix(default_prefix(), DEFAULT_PREFIX_TIMEOUT_MS)
    }
}

impl BindTable {
    pub fn with_prefix(prefix: KeyChord, prefix_timeout_ms: u64) -> Self {
        let prefix = prefix.without_prefix();
        let mut table = Self {
            prefix,
            prefix_timeout_ms,
            normal_direct: BTreeMap::new(),
            normal_prefixed: BTreeMap::new(),
            copy: BTreeMap::new(),
            resize: BTreeMap::new(),
            diff: BTreeMap::new(),
        };
        table.install_defaults();
        table
    }

    pub fn prefix(&self) -> KeyChord {
        self.prefix
    }

    pub fn prefix_timeout_ms(&self) -> u64 {
        self.prefix_timeout_ms
    }

    pub fn resolve(&self, mode: Mode, prefix_pending: bool, chord: &KeyChord) -> Option<&Action> {
        let chord = chord.without_prefix();
        match (mode, prefix_pending) {
            (Mode::Normal, true) => self.normal_prefixed.get(&chord),
            (Mode::Normal, false) => self.normal_direct.get(&chord),
            (Mode::Copy, _) => self.copy.get(&chord),
            (Mode::Resize, _) => self.resize.get(&chord),
            (Mode::Diff, _) => self.diff.get(&chord),
        }
    }

    pub fn hints(&self, mode: Mode, prefix_pending: bool) -> Vec<(String, String)> {
        let bindings = match (mode, prefix_pending) {
            (Mode::Normal, true) => &self.normal_prefixed,
            (Mode::Normal, false) => &self.normal_direct,
            (Mode::Copy, _) => &self.copy,
            (Mode::Resize, _) => &self.resize,
            (Mode::Diff, _) => &self.diff,
        };
        bindings
            .iter()
            .map(|(key, action)| (key.to_string(), action.name().to_string()))
            .collect()
    }

    fn bindings_mut(&mut self, mode: Mode, prefixed: bool) -> &mut BTreeMap<KeyChord, Action> {
        match (mode, prefixed) {
            (Mode::Normal, true) => &mut self.normal_prefixed,
            (Mode::Normal, false) => &mut self.normal_direct,
            (Mode::Copy, _) => &mut self.copy,
            (Mode::Resize, _) => &mut self.resize,
            (Mode::Diff, _) => &mut self.diff,
        }
    }

    fn apply(&mut self, mode: Mode, chord: KeyChord, action: Option<Action>) {
        let prefixed = mode == Mode::Normal && chord.prefix;
        let key = chord.without_prefix();
        let bindings = self.bindings_mut(mode, prefixed);
        if let Some(action) = action {
            bindings.insert(key, action);
        } else {
            bindings.remove(&key);
        }
    }

    fn bind(&mut self, mode: Mode, chord: &str, action: Action) {
        if let Ok(chord) = chord.parse::<KeyChord>() {
            self.apply(mode, chord, Some(action));
        }
    }

    fn install_defaults(&mut self) {
        self.bind(Mode::Normal, "prefix c", Action::NewTab);
        self.bind(Mode::Normal, "prefix n", Action::NextTab);
        self.bind(Mode::Normal, "prefix p", Action::PrevTab);
        self.bind(Mode::Normal, "prefix %", Action::SplitH);
        self.bind(Mode::Normal, "prefix \"", Action::SplitV);
        self.bind(Mode::Normal, "prefix x", Action::ClosePane);
        self.bind(Mode::Normal, "prefix d", Action::Detach);
        self.bind(Mode::Normal, "prefix [", Action::EnterCopyMode);
        self.bind(Mode::Normal, "prefix z", Action::ZoomToggle);
        self.bind(Mode::Normal, "prefix r", Action::EnterResizeMode);
        self.bind(Mode::Normal, "prefix ?", Action::ShowKeyHints);
        self.bind(Mode::Normal, "prefix g", Action::OpenDiffView);
        self.bind(Mode::Normal, "prefix shift+g", Action::OpenDiffViewStaged);
        self.bind(Mode::Normal, "prefix shift+j", Action::JumpNextDone);
        self.bind(Mode::Normal, "prefix shift+b", Action::JumpNextBlocked);
        self.bind(Mode::Normal, "prefix o", Action::JumpBack);
        self.bind(Mode::Normal, "prefix b", Action::ToggleSidebar);
        self.bind(
            Mode::Normal,
            "prefix left",
            Action::FocusPane(Direction::Left),
        );
        self.bind(
            Mode::Normal,
            "prefix right",
            Action::FocusPane(Direction::Right),
        );
        self.bind(Mode::Normal, "prefix up", Action::FocusPane(Direction::Up));
        self.bind(
            Mode::Normal,
            "prefix down",
            Action::FocusPane(Direction::Down),
        );
        self.bind(
            Mode::Normal,
            "ctrl+alt+h",
            Action::FocusPane(Direction::Left),
        );
        self.bind(
            Mode::Normal,
            "ctrl+alt+j",
            Action::FocusPane(Direction::Down),
        );
        self.bind(Mode::Normal, "ctrl+alt+k", Action::FocusPane(Direction::Up));
        self.bind(
            Mode::Normal,
            "ctrl+alt+l",
            Action::FocusPane(Direction::Right),
        );
        self.apply(
            Mode::Normal,
            self.prefix.with_prefix(),
            Some(Action::SendPrefix),
        );
        for index in 1..=9 {
            let chord = KeyChord::new(Key::Char(char::from(b'0' + index))).with_prefix();
            self.apply(Mode::Normal, chord, Some(Action::GotoTab(index)));
        }

        self.bind(Mode::Copy, "h", Action::CopyMoveLeft);
        self.bind(Mode::Copy, "j", Action::CopyMoveDown);
        self.bind(Mode::Copy, "k", Action::CopyMoveUp);
        self.bind(Mode::Copy, "l", Action::CopyMoveRight);
        self.bind(Mode::Copy, "left", Action::CopyMoveLeft);
        self.bind(Mode::Copy, "down", Action::CopyMoveDown);
        self.bind(Mode::Copy, "up", Action::CopyMoveUp);
        self.bind(Mode::Copy, "right", Action::CopyMoveRight);
        self.bind(Mode::Copy, "w", Action::CopyWordForward);
        self.bind(Mode::Copy, "b", Action::CopyWordBack);
        self.bind(Mode::Copy, "{", Action::CopyParagraphPrev);
        self.bind(Mode::Copy, "}", Action::CopyParagraphNext);
        self.bind(Mode::Copy, "0", Action::CopyLineStart);
        self.bind(Mode::Copy, "$", Action::CopyLineEnd);
        self.bind(Mode::Copy, "g", Action::CopyTop);
        self.bind(Mode::Copy, "shift+g", Action::CopyBottom);
        self.bind(Mode::Copy, "ctrl+u", Action::CopyPageUp);
        self.bind(Mode::Copy, "ctrl+d", Action::CopyPageDown);
        self.bind(Mode::Copy, "/", Action::CopySearch);
        self.bind(Mode::Copy, "n", Action::CopySearchNext);
        self.bind(Mode::Copy, "shift+n", Action::CopySearchPrev);
        self.bind(Mode::Copy, "v", Action::CopyStartSelection);
        self.bind(Mode::Copy, "y", Action::CopySelection);
        self.bind(Mode::Copy, "q", Action::ExitMode);
        self.bind(Mode::Copy, "esc", Action::ExitMode);

        self.bind(Mode::Resize, "h", Action::Resize(Direction::Left, 5));
        self.bind(Mode::Resize, "j", Action::Resize(Direction::Down, 5));
        self.bind(Mode::Resize, "k", Action::Resize(Direction::Up, 5));
        self.bind(Mode::Resize, "l", Action::Resize(Direction::Right, 5));
        self.bind(Mode::Resize, "left", Action::Resize(Direction::Left, 5));
        self.bind(Mode::Resize, "down", Action::Resize(Direction::Down, 5));
        self.bind(Mode::Resize, "up", Action::Resize(Direction::Up, 5));
        self.bind(Mode::Resize, "right", Action::Resize(Direction::Right, 5));
        self.bind(Mode::Resize, "q", Action::ExitMode);
        self.bind(Mode::Resize, "esc", Action::ExitMode);

        self.bind(Mode::Diff, "j", Action::DiffScrollDown);
        self.bind(Mode::Diff, "k", Action::DiffScrollUp);
        self.bind(Mode::Diff, "n", Action::DiffNextHunk);
        self.bind(Mode::Diff, "p", Action::DiffPrevHunk);
        self.bind(Mode::Diff, "shift+j", Action::DiffNextFile);
        self.bind(Mode::Diff, "shift+k", Action::DiffPrevFile);
        self.bind(Mode::Diff, "tab", Action::DiffToggleFocus);
        self.bind(Mode::Diff, "s", Action::DiffStageHunk);
        self.bind(Mode::Diff, "x", Action::DiffDiscardHunk);
        self.bind(Mode::Diff, "v", Action::DiffToggleView);
        self.bind(Mode::Diff, "w", Action::DiffToggleWatch);
        self.bind(Mode::Diff, "y", Action::DiffConfirmYes);
        self.bind(Mode::Diff, "q", Action::ExitMode);
        self.bind(Mode::Diff, "esc", Action::ExitMode);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedConfig {
    pub table: BindTable,
    pub notifications: NotificationConfig,
    pub warnings: Vec<ConfigWarning>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum NotificationBackend {
    #[default]
    Auto,
    Native,
    Osc,
    Bell,
    None,
}

impl FromStr for NotificationBackend {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "auto" => Ok(Self::Auto),
            "native" => Ok(Self::Native),
            "osc" => Ok(Self::Osc),
            "bell" => Ok(Self::Bell),
            "none" => Ok(Self::None),
            other => Err(format!("invalid notification backend `{other}`")),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationHooks {
    pub command: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationConfig {
    pub enabled: bool,
    pub on: Vec<String>,
    pub focused_pane: bool,
    pub min_working_secs: u64,
    pub backend: NotificationBackend,
    pub hooks: NotificationHooks,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            on: vec!["done".to_string(), "blocked".to_string()],
            focused_pane: false,
            min_working_secs: DEFAULT_MIN_WORKING_SECS,
            backend: NotificationBackend::Auto,
            hooks: NotificationHooks {
                command: String::new(),
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigWarning {
    pub entry: Option<String>,
    pub message: String,
}

impl ConfigWarning {
    fn new(entry: impl Into<Option<String>>, message: impl Into<String>) -> Self {
        Self {
            entry: entry.into(),
            message: message.into(),
        }
    }
}

pub fn default_prefix() -> KeyChord {
    KeyChord::with_mods(Key::Char('b'), Mods::CTRL)
}

pub fn config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("MUSTER_CONFIG") {
        return Some(PathBuf::from(path));
    }
    if let Some(config_home) = std::env::var_os("XDG_CONFIG_HOME") {
        return Some(
            PathBuf::from(config_home)
                .join("muster")
                .join("config.toml"),
        );
    }
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join(".config")
            .join("muster")
            .join("config.toml")
    })
}

pub fn load_config() -> LoadedConfig {
    let Some(path) = config_path() else {
        return LoadedConfig {
            table: BindTable::default(),
            notifications: NotificationConfig::default(),
            warnings: Vec::new(),
        };
    };
    load_config_from_path(path)
}

pub fn load_config_from_path(path: impl AsRef<Path>) -> LoadedConfig {
    let path = path.as_ref();
    match fs::read_to_string(path) {
        Ok(config) => load_config_str(&config),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => LoadedConfig {
            table: BindTable::default(),
            notifications: NotificationConfig::default(),
            warnings: Vec::new(),
        },
        Err(error) => LoadedConfig {
            table: BindTable::default(),
            notifications: NotificationConfig::default(),
            warnings: vec![ConfigWarning::new(
                None,
                format!("failed to read config `{}`: {error}", path.display()),
            )],
        },
    }
}

pub fn load_config_str(config: &str) -> LoadedConfig {
    let root = match config.parse::<toml::Table>() {
        Ok(root) => root,
        Err(error) => {
            return LoadedConfig {
                table: BindTable::default(),
                notifications: NotificationConfig::default(),
                warnings: vec![ConfigWarning::new(
                    None,
                    format!("failed to parse config: {error}"),
                )],
            };
        }
    };

    let mut warnings = Vec::new();
    let notifications = parse_notifications(&root, &mut warnings);
    let Some(keys) = root.get("keys").and_then(Value::as_table) else {
        if root.get("keys").is_some() {
            warnings.push(ConfigWarning::new(
                Some("keys".to_string()),
                "keys must be a table",
            ));
        }
        return LoadedConfig {
            table: BindTable::default(),
            notifications,
            warnings,
        };
    };
    let prefix = match keys.get("prefix") {
        Some(Value::String(value)) => match value.parse::<KeyChord>() {
            Ok(chord) if !chord.prefix => chord,
            Ok(_) => {
                warnings.push(ConfigWarning::new(
                    Some("keys.prefix".to_string()),
                    "prefix key must not include the `prefix` marker",
                ));
                default_prefix()
            }
            Err(error) => {
                warnings.push(ConfigWarning::new(
                    Some("keys.prefix".to_string()),
                    format!("invalid prefix `{value}`: {error}"),
                ));
                default_prefix()
            }
        },
        Some(_) => {
            warnings.push(ConfigWarning::new(
                Some("keys.prefix".to_string()),
                "prefix must be a string",
            ));
            default_prefix()
        }
        None => default_prefix(),
    };

    let prefix_timeout_ms = match keys.get("prefix_timeout_ms") {
        Some(Value::Integer(value)) => match u64::try_from(*value) {
            Ok(value) => value,
            Err(_) => {
                warnings.push(ConfigWarning::new(
                    Some("keys.prefix_timeout_ms".to_string()),
                    "prefix_timeout_ms must be non-negative",
                ));
                DEFAULT_PREFIX_TIMEOUT_MS
            }
        },
        Some(_) => {
            warnings.push(ConfigWarning::new(
                Some("keys.prefix_timeout_ms".to_string()),
                "prefix_timeout_ms must be an integer",
            ));
            DEFAULT_PREFIX_TIMEOUT_MS
        }
        None => DEFAULT_PREFIX_TIMEOUT_MS,
    };

    let mut table = BindTable::with_prefix(prefix, prefix_timeout_ms);
    for mode in [Mode::Normal, Mode::Copy, Mode::Resize, Mode::Diff] {
        let entry = format!("keys.{}", mode.config_name());
        match keys.get(mode.config_name()) {
            Some(Value::Table(bindings)) => {
                merge_bindings(&mut table, mode, bindings, &mut warnings);
            }
            Some(_) => warnings.push(ConfigWarning::new(
                Some(entry),
                "mode bindings must be a table",
            )),
            None => {}
        }
    }

    LoadedConfig {
        table,
        notifications,
        warnings,
    }
}

fn parse_notifications(
    root: &toml::Table,
    warnings: &mut Vec<ConfigWarning>,
) -> NotificationConfig {
    let mut config = NotificationConfig::default();
    let Some(notifications) = root.get("notifications") else {
        return config;
    };
    let Some(notifications) = notifications.as_table() else {
        warnings.push(ConfigWarning::new(
            Some("notifications".to_string()),
            "notifications must be a table",
        ));
        return config;
    };

    match notifications.get("enabled") {
        Some(Value::Boolean(value)) => config.enabled = *value,
        Some(_) => warnings.push(ConfigWarning::new(
            Some("notifications.enabled".to_string()),
            "enabled must be a boolean",
        )),
        None => {}
    }
    match notifications.get("on") {
        Some(Value::Array(values)) => {
            let mut on = Vec::new();
            let mut valid = true;
            for value in values {
                if let Some(state) = value.as_str() {
                    match state {
                        "idle" | "working" | "blocked" | "done" => on.push(state.to_string()),
                        _ => valid = false,
                    }
                } else {
                    valid = false;
                }
            }
            if valid {
                config.on = on;
            } else {
                warnings.push(ConfigWarning::new(
                    Some("notifications.on".to_string()),
                    "on must be an array of agent states",
                ));
            }
        }
        Some(_) => warnings.push(ConfigWarning::new(
            Some("notifications.on".to_string()),
            "on must be an array",
        )),
        None => {}
    }
    match notifications.get("focused_pane") {
        Some(Value::Boolean(value)) => config.focused_pane = *value,
        Some(_) => warnings.push(ConfigWarning::new(
            Some("notifications.focused_pane".to_string()),
            "focused_pane must be a boolean",
        )),
        None => {}
    }
    match notifications.get("min_working_secs") {
        Some(Value::Integer(value)) => match u64::try_from(*value) {
            Ok(value) => config.min_working_secs = value,
            Err(_) => warnings.push(ConfigWarning::new(
                Some("notifications.min_working_secs".to_string()),
                "min_working_secs must be non-negative",
            )),
        },
        Some(_) => warnings.push(ConfigWarning::new(
            Some("notifications.min_working_secs".to_string()),
            "min_working_secs must be an integer",
        )),
        None => {}
    }
    match notifications.get("backend") {
        Some(Value::String(value)) => match value.parse::<NotificationBackend>() {
            Ok(backend) => config.backend = backend,
            Err(error) => warnings.push(ConfigWarning::new(
                Some("notifications.backend".to_string()),
                error,
            )),
        },
        Some(_) => warnings.push(ConfigWarning::new(
            Some("notifications.backend".to_string()),
            "backend must be a string",
        )),
        None => {}
    }
    match notifications.get("hooks") {
        Some(Value::Table(hooks)) => match hooks.get("command") {
            Some(Value::String(value)) => config.hooks.command = value.clone(),
            Some(_) => warnings.push(ConfigWarning::new(
                Some("notifications.hooks.command".to_string()),
                "command must be a string",
            )),
            None => {}
        },
        Some(_) => warnings.push(ConfigWarning::new(
            Some("notifications.hooks".to_string()),
            "hooks must be a table",
        )),
        None => {}
    }
    config
}

fn merge_bindings(
    table: &mut BindTable,
    mode: Mode,
    bindings: &toml::Table,
    warnings: &mut Vec<ConfigWarning>,
) {
    let mut seen = BTreeSet::<(bool, KeyChord)>::new();
    for (raw_chord, raw_action) in bindings {
        let entry = format!("keys.{}.{}", mode.config_name(), raw_chord);
        let chord = match raw_chord.parse::<KeyChord>() {
            Ok(chord) => chord,
            Err(error) => {
                warnings.push(ConfigWarning::new(
                    Some(entry),
                    format!("invalid key chord `{raw_chord}`: {error}"),
                ));
                continue;
            }
        };
        if mode != Mode::Normal && chord.prefix {
            warnings.push(ConfigWarning::new(
                Some(entry),
                "only normal mode bindings may use the `prefix` marker",
            ));
            continue;
        }

        let conflict_key = (mode == Mode::Normal && chord.prefix, chord.without_prefix());
        if !seen.insert(conflict_key) {
            warnings.push(ConfigWarning::new(
                Some(entry),
                format!("conflicting binding for `{}`", chord.without_prefix()),
            ));
            continue;
        }

        let action = match parse_binding_action(raw_action) {
            Ok(action) => action,
            Err(error) => {
                warnings.push(ConfigWarning::new(
                    Some(entry),
                    format!("invalid action for `{raw_chord}`: {error}"),
                ));
                continue;
            }
        };
        if let Some(action) = &action
            && !action.is_implemented()
        {
            warnings.push(ConfigWarning::new(
                Some(entry.clone()),
                format!("action `{}` is not implemented yet", action.name()),
            ));
        }
        table.apply(mode, chord, action);
    }
}

fn parse_binding_action(value: &Value) -> Result<Option<Action>, toml::de::Error> {
    if value.as_str() == Some("none") {
        return Ok(None);
    }
    value.clone().try_into::<Action>().map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(value: &str) -> KeyChord {
        value.parse::<KeyChord>().expect("valid key chord")
    }

    #[test]
    fn parses_key_chords() {
        assert_eq!(
            chord("ctrl+a"),
            KeyChord {
                prefix: false,
                mods: Mods::CTRL,
                key: Key::Char('a')
            }
        );
        assert_eq!(chord("prefix \"").key, Key::Char('"'));
        assert_eq!(
            chord("ctrl+alt+h"),
            KeyChord {
                prefix: false,
                mods: Mods {
                    ctrl: true,
                    alt: true,
                    shift: false
                },
                key: Key::Char('h')
            }
        );
        assert_eq!(chord("f12").key, Key::F(12));
        assert_eq!(chord("pageup").key, Key::PageUp);
    }

    #[test]
    fn rejects_invalid_key_chords() {
        assert_eq!("".parse::<KeyChord>(), Err(KeyParseError::Empty));
        assert!(matches!(
            "super+x".parse::<KeyChord>(),
            Err(KeyParseError::UnknownModifier(_))
        ));
        assert!(matches!(
            "ctrl+ctrl+x".parse::<KeyChord>(),
            Err(KeyParseError::DuplicateModifier(_))
        ));
        assert!(matches!(
            "ctrl+unknown".parse::<KeyChord>(),
            Err(KeyParseError::UnknownKey(_))
        ));
    }

    #[test]
    fn normalizes_shift_character_keys() {
        assert_eq!(chord("shift+j"), chord("J"));
        assert_eq!(chord("prefix shift+j"), chord("prefix J"));
        assert_eq!(
            chord("shift+left"),
            KeyChord {
                prefix: false,
                mods: Mods::SHIFT,
                key: Key::Left
            }
        );
    }

    #[test]
    fn resolves_default_bindings() {
        let table = BindTable::default();
        assert_eq!(
            table.resolve(Mode::Normal, false, &chord("ctrl+alt+h")),
            Some(&Action::FocusPane(Direction::Left))
        );
        assert_eq!(
            table.resolve(Mode::Normal, true, &chord("%")),
            Some(&Action::SplitH)
        );
        assert_eq!(
            table.resolve(Mode::Normal, true, &chord("ctrl+b")),
            Some(&Action::SendPrefix)
        );
        assert_eq!(
            table.resolve(Mode::Normal, true, &chord("g")),
            Some(&Action::OpenDiffView)
        );
        assert_eq!(
            table.resolve(Mode::Normal, true, &chord("shift+g")),
            Some(&Action::OpenDiffViewStaged)
        );
        assert_eq!(
            table.resolve(Mode::Diff, false, &chord("n")),
            Some(&Action::DiffNextHunk)
        );
        assert_eq!(
            table.resolve(Mode::Diff, false, &chord("shift+j")),
            Some(&Action::DiffNextFile)
        );
        assert_eq!(
            table.resolve(Mode::Diff, false, &chord("y")),
            Some(&Action::DiffConfirmYes)
        );
    }

    #[test]
    fn merges_config_and_detects_conflicts() {
        let loaded = load_config_str(
            r#"
            [keys]
            prefix = "ctrl+a"

            [keys.normal]
            "prefix J" = "next_tab"
            "prefix shift+j" = "prev_tab"
            "ctrl+alt+h" = "detach"
            "#,
        );

        assert_eq!(loaded.table.prefix(), chord("ctrl+a"));
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.message.contains("conflicting binding"))
        );
        assert_eq!(
            loaded
                .table
                .resolve(Mode::Normal, false, &chord("ctrl+alt+h")),
            Some(&Action::Detach)
        );
        assert_eq!(
            loaded.table.resolve(Mode::Normal, true, &chord("ctrl+a")),
            Some(&Action::SendPrefix)
        );
    }

    #[test]
    fn none_unbinds_default_entry() {
        let loaded = load_config_str(
            r#"
            [keys.normal]
            "prefix x" = "none"
            "#,
        );

        assert_eq!(loaded.table.resolve(Mode::Normal, true, &chord("x")), None);
        assert!(loaded.warnings.is_empty());
    }

    #[test]
    fn merges_diff_mode_bindings() {
        let loaded = load_config_str(
            r#"
            [keys.diff]
            "j" = "diff_next_hunk"
            "q" = "none"
            "#,
        );

        assert_eq!(
            loaded.table.resolve(Mode::Diff, false, &chord("j")),
            Some(&Action::DiffNextHunk)
        );
        assert_eq!(loaded.table.resolve(Mode::Diff, false, &chord("q")), None);
    }

    #[test]
    fn invalid_entries_keep_defaults() {
        let loaded = load_config_str(
            r#"
            [keys.normal]
            "prefix x" = "definitely_not_real"
            "ctrl+ctrl+h" = "detach"
            "#,
        );

        assert_eq!(
            loaded.table.resolve(Mode::Normal, true, &chord("x")),
            Some(&Action::ClosePane)
        );
        assert_eq!(loaded.warnings.len(), 2);
    }

    #[test]
    fn parses_goto_tab_argument() {
        let loaded = load_config_str(
            r#"
            [keys.normal]
            "prefix 1" = { action = "goto_tab", index = 1 }
            "#,
        );

        assert_eq!(
            loaded.table.resolve(Mode::Normal, true, &chord("1")),
            Some(&Action::GotoTab(1))
        );
    }

    #[test]
    fn warns_for_unimplemented_actions() {
        let loaded = load_config_str(
            r#"
            [keys.normal]
            "prefix g" = "open_diff_view"
            "#,
        );

        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.message.contains("not implemented"))
        );
        assert_eq!(
            loaded.table.resolve(Mode::Normal, true, &chord("g")),
            Some(&Action::OpenDiffView)
        );
    }

    #[test]
    fn parses_notification_config() {
        let loaded = load_config_str(
            r#"
            [notifications]
            enabled = false
            on = ["done"]
            focused_pane = true
            min_working_secs = 3
            backend = "bell"

            [notifications.hooks]
            command = "printf '%s' {state}"
            "#,
        );

        assert!(!loaded.notifications.enabled);
        assert_eq!(loaded.notifications.on, vec!["done"]);
        assert!(loaded.notifications.focused_pane);
        assert_eq!(loaded.notifications.min_working_secs, 3);
        assert_eq!(loaded.notifications.backend, NotificationBackend::Bell);
        assert_eq!(loaded.notifications.hooks.command, "printf '%s' {state}");
        assert!(loaded.warnings.is_empty());
    }

    #[test]
    fn invalid_notification_values_fall_back_to_defaults() {
        let loaded = load_config_str(
            r#"
            [notifications]
            enabled = "yes"
            on = ["done", "nope"]
            focused_pane = 1
            min_working_secs = -1
            backend = "pager"

            [notifications.hooks]
            command = 9
            "#,
        );

        assert_eq!(loaded.notifications, NotificationConfig::default());
        assert_eq!(loaded.warnings.len(), 6);
    }

    #[test]
    fn action_snake_case_round_trip() {
        let actions = [
            Action::FocusPane(Direction::Left),
            Action::FocusPaneLast,
            Action::JumpNextDone,
            Action::JumpNextBlocked,
            Action::JumpBack,
            Action::NextTab,
            Action::PrevTab,
            Action::GotoTab(7),
            Action::NextWorkspace,
            Action::PrevWorkspace,
            Action::SplitH,
            Action::SplitV,
            Action::ClosePane,
            Action::ZoomToggle,
            Action::EnterResizeMode,
            Action::Resize(Direction::Right, 5),
            Action::RotatePanes,
            Action::Detach,
            Action::RenameTab,
            Action::NewTab,
            Action::NewWorkspace,
            Action::KillPane,
            Action::KillServer,
            Action::ToggleSidebar,
            Action::EnterCopyMode,
            Action::OpenDiffView,
            Action::OpenDiffViewStaged,
            Action::ShowKeyHints,
            Action::CommandPrompt,
            Action::SendPrefix,
            Action::CopyMoveLeft,
            Action::CopyMoveRight,
            Action::CopyMoveUp,
            Action::CopyMoveDown,
            Action::CopyWordForward,
            Action::CopyWordBack,
            Action::CopyParagraphPrev,
            Action::CopyParagraphNext,
            Action::CopyLineStart,
            Action::CopyLineEnd,
            Action::CopyTop,
            Action::CopyBottom,
            Action::CopyPageUp,
            Action::CopyPageDown,
            Action::CopySearch,
            Action::CopySearchNext,
            Action::CopySearchPrev,
            Action::CopyStartSelection,
            Action::CopySelection,
            Action::DiffScrollDown,
            Action::DiffScrollUp,
            Action::DiffNextHunk,
            Action::DiffPrevHunk,
            Action::DiffNextFile,
            Action::DiffPrevFile,
            Action::DiffToggleFocus,
            Action::DiffStageHunk,
            Action::DiffDiscardHunk,
            Action::DiffToggleView,
            Action::DiffToggleWatch,
            Action::DiffConfirmYes,
            Action::DiffConfirmNo,
            Action::ExitMode,
        ];

        for action in actions {
            let value = Value::try_from(action.clone()).expect("serialize action");
            let round_trip = value.try_into::<Action>().expect("deserialize action");
            assert_eq!(round_trip, action);
        }
    }
}
