use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct PaneId(u64);

impl PaneId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for PaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct TabId(u64);

impl TabId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for TabId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum SplitDir {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FocusDir {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Node {
    Leaf(PaneId),
    Split {
        dir: SplitDir,
        ratio: Ratio,
        first: Box<Node>,
        second: Box<Node>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct Ratio(f32);

impl Ratio {
    pub fn new(value: f32) -> Self {
        Self(value.clamp(0.1, 0.9))
    }

    pub fn get(self) -> f32 {
        self.0
    }
}

impl Eq for Ratio {}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LayoutTree {
    root: Node,
}

impl LayoutTree {
    pub fn new(first_pane: PaneId) -> Self {
        Self {
            root: Node::Leaf(first_pane),
        }
    }

    pub fn with_root(root: Node) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Node {
        &self.root
    }

    pub fn panes(&self) -> Vec<PaneId> {
        let mut panes = Vec::new();
        collect_panes(&self.root, &mut panes);
        panes
    }

    pub fn contains(&self, pane: PaneId) -> bool {
        self.panes().contains(&pane)
    }

    pub fn split(&mut self, pane: PaneId, dir: SplitDir, new_pane: PaneId) -> bool {
        split_node(&mut self.root, pane, dir, new_pane)
    }

    pub fn resize_ratio(&mut self, pane: PaneId, dir: FocusDir, delta: f32) -> bool {
        resize_ratio_node(&mut self.root, pane, dir, delta).resized
    }

    pub fn close(&mut self, pane: PaneId) -> Option<PaneId> {
        let mut next_focus = None;
        if matches!(self.root, Node::Leaf(id) if id == pane) {
            return None;
        }
        if close_node(&mut self.root, pane, &mut next_focus) {
            return next_focus.or_else(|| self.panes().into_iter().next());
        }
        None
    }

    pub fn neighbor(&self, pane: PaneId, dir: FocusDir, area: Rect) -> Option<PaneId> {
        let rects = self.compute_rects(area);
        let current = rects.iter().find(|(candidate, _)| *candidate == pane)?.1;
        let current_cx = center_x(current);
        let current_cy = center_y(current);
        rects
            .into_iter()
            .filter(|(candidate, _)| *candidate != pane)
            .filter(|(_, rect)| match dir {
                FocusDir::Left => rect.x.saturating_add(rect.width) <= current.x,
                FocusDir::Right => current.x.saturating_add(current.width) <= rect.x,
                FocusDir::Up => rect.y.saturating_add(rect.height) <= current.y,
                FocusDir::Down => current.y.saturating_add(current.height) <= rect.y,
            })
            .min_by_key(|(_, rect)| match dir {
                FocusDir::Left | FocusDir::Right => {
                    center_x(*rect).abs_diff(current_cx) + center_y(*rect).abs_diff(current_cy) * 4
                }
                FocusDir::Up | FocusDir::Down => {
                    center_y(*rect).abs_diff(current_cy) + center_x(*rect).abs_diff(current_cx) * 4
                }
            })
            .map(|(candidate, _)| candidate)
    }

    pub fn compute_rects(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        let mut rects = Vec::new();
        compute_node_rects(&self.root, area, &mut rects);
        rects
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Tab {
    pub id: TabId,
    pub title: String,
    pub layout: LayoutTree,
    pub focused: PaneId,
    pub zoomed: Option<PaneId>,
}

impl Tab {
    pub fn compute_rects(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        if let Some(pane) = self.zoomed
            && self.layout.contains(pane)
        {
            return vec![(pane, area)];
        }
        self.layout.compute_rects(area)
    }

    pub fn toggle_zoom(&mut self) {
        if self.zoomed == Some(self.focused) {
            self.zoomed = None;
        } else if self.layout.contains(self.focused) {
            self.zoomed = Some(self.focused);
        }
    }

    pub fn clear_zoom(&mut self) {
        self.zoomed = None;
    }

    pub fn clear_missing_zoom(&mut self) {
        if let Some(pane) = self.zoomed
            && !self.layout.contains(pane)
        {
            self.zoomed = None;
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Session {
    pub tabs: Vec<Tab>,
    pub active: usize,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Workspace;

/// Agent execution state as detected by muster-server (report, output
/// heuristics or process/timeout fallback). Urgency order for rollup and
/// conflict resolution is `Blocked > Done > Working > Idle`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Idle,
    Working,
    Blocked,
    Done,
}

impl AgentState {
    /// Urgency ranking used by [`rollup`]: higher wins.
    pub const fn urgency(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Working => 1,
            Self::Done => 2,
            Self::Blocked => 3,
        }
    }
}

impl fmt::Display for AgentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
        })
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
#[error("invalid agent state `{0}`")]
pub struct AgentStateParseError(String);

impl FromStr for AgentState {
    type Err = AgentStateParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "idle" => Ok(Self::Idle),
            "working" => Ok(Self::Working),
            "blocked" => Ok(Self::Blocked),
            "done" => Ok(Self::Done),
            other => Err(AgentStateParseError(other.to_string())),
        }
    }
}

/// Rolls a set of pane states up to a single representative state for a
/// tab/workspace, using urgency order `Blocked > Done > Working > Idle`.
/// An empty slice rolls up to `Idle`.
pub fn rollup(states: &[AgentState]) -> AgentState {
    states
        .iter()
        .copied()
        .max_by_key(|state| state.urgency())
        .unwrap_or(AgentState::Idle)
}

/// Agent kind as detected by process-name matching against `agents.toml`
/// profiles (`Custom` covers user-defined profiles beyond the built-ins).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Unknown,
    Shell,
    Claude,
    Codex,
    Custom(String),
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown => f.write_str("unknown"),
            Self::Shell => f.write_str("shell"),
            Self::Claude => f.write_str("claude"),
            Self::Codex => f.write_str("codex"),
            Self::Custom(name) => f.write_str(name),
        }
    }
}

/// Per-pane agent status surfaced to clients via `LayoutView`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentInfo {
    pub kind: AgentKind,
    pub state: AgentState,
    /// Milliseconds elapsed since the last state transition.
    pub since_ms: u64,
}

impl Default for AgentInfo {
    fn default() -> Self {
        Self {
            kind: AgentKind::Shell,
            state: AgentState::Idle,
            since_ms: 0,
        }
    }
}

fn split_node(node: &mut Node, target: PaneId, dir: SplitDir, new_pane: PaneId) -> bool {
    match node {
        Node::Leaf(id) if *id == target => {
            *node = Node::Split {
                dir,
                ratio: Ratio::new(0.5),
                first: Box::new(Node::Leaf(target)),
                second: Box::new(Node::Leaf(new_pane)),
            };
            true
        }
        Node::Leaf(_) => false,
        Node::Split { first, second, .. } => {
            split_node(first, target, dir, new_pane) || split_node(second, target, dir, new_pane)
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ResizeResult {
    contains: bool,
    resized: bool,
}

fn resize_ratio_node(node: &mut Node, target: PaneId, dir: FocusDir, delta: f32) -> ResizeResult {
    match node {
        Node::Leaf(id) => ResizeResult {
            contains: *id == target,
            resized: false,
        },
        Node::Split {
            dir: split_dir,
            ratio,
            first,
            second,
        } => {
            let first_result = resize_ratio_node(first, target, dir, delta);
            if first_result.resized {
                return ResizeResult {
                    contains: true,
                    resized: true,
                };
            }
            let second_result = resize_ratio_node(second, target, dir, delta);
            if second_result.resized {
                return ResizeResult {
                    contains: true,
                    resized: true,
                };
            }
            let contains = first_result.contains || second_result.contains;
            if contains && resize_dir_matches_split(dir, *split_dir) {
                let signed_delta = resize_delta_for_dir(dir, delta);
                *ratio = Ratio::new(ratio.get() + signed_delta);
                return ResizeResult {
                    contains: true,
                    resized: true,
                };
            }
            ResizeResult {
                contains,
                resized: false,
            }
        }
    }
}

fn resize_dir_matches_split(dir: FocusDir, split_dir: SplitDir) -> bool {
    matches!(
        (dir, split_dir),
        (FocusDir::Left | FocusDir::Right, SplitDir::Horizontal)
            | (FocusDir::Up | FocusDir::Down, SplitDir::Vertical)
    )
}

fn resize_delta_for_dir(dir: FocusDir, delta: f32) -> f32 {
    match dir {
        FocusDir::Right | FocusDir::Down => delta,
        FocusDir::Left | FocusDir::Up => -delta,
    }
}

fn close_node(node: &mut Node, target: PaneId, next_focus: &mut Option<PaneId>) -> bool {
    match node {
        Node::Leaf(_) => false,
        Node::Split { first, second, .. } => {
            if matches!(first.as_ref(), Node::Leaf(id) if *id == target) {
                *next_focus = first_leaf(second);
                *node = (**second).clone();
                return true;
            }
            if matches!(second.as_ref(), Node::Leaf(id) if *id == target) {
                *next_focus = first_leaf(first);
                *node = (**first).clone();
                return true;
            }
            close_node(first, target, next_focus) || close_node(second, target, next_focus)
        }
    }
}

fn first_leaf(node: &Node) -> Option<PaneId> {
    match node {
        Node::Leaf(id) => Some(*id),
        Node::Split { first, .. } => first_leaf(first),
    }
}

fn collect_panes(node: &Node, panes: &mut Vec<PaneId>) {
    match node {
        Node::Leaf(id) => panes.push(*id),
        Node::Split { first, second, .. } => {
            collect_panes(first, panes);
            collect_panes(second, panes);
        }
    }
}

fn compute_node_rects(node: &Node, area: Rect, rects: &mut Vec<(PaneId, Rect)>) {
    match node {
        Node::Leaf(pane) => rects.push((*pane, area)),
        Node::Split {
            dir,
            ratio,
            first,
            second,
        } => {
            let (first_area, second_area) = split_area(area, *dir, ratio.get());
            compute_node_rects(first, first_area, rects);
            compute_node_rects(second, second_area, rects);
        }
    }
}

fn split_area(area: Rect, dir: SplitDir, ratio: f32) -> (Rect, Rect) {
    match dir {
        SplitDir::Horizontal => {
            let first_width = split_len(area.width, ratio);
            let second_width = area.width.saturating_sub(first_width);
            (
                Rect::new(area.x, area.y, first_width, area.height),
                Rect::new(
                    area.x.saturating_add(first_width),
                    area.y,
                    second_width,
                    area.height,
                ),
            )
        }
        SplitDir::Vertical => {
            let first_height = split_len(area.height, ratio);
            let second_height = area.height.saturating_sub(first_height);
            (
                Rect::new(area.x, area.y, area.width, first_height),
                Rect::new(
                    area.x,
                    area.y.saturating_add(first_height),
                    area.width,
                    second_height,
                ),
            )
        }
    }
}

fn split_len(total: u16, ratio: f32) -> u16 {
    if total <= 1 {
        return total;
    }
    let split = (f32::from(total) * ratio).round() as u16;
    split.clamp(1, total.saturating_sub(1))
}

fn center_x(rect: Rect) -> u16 {
    rect.x.saturating_add(rect.width / 2)
}

fn center_y(rect: Rect) -> u16 {
    rect.y.saturating_add(rect.height / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(id: u64) -> PaneId {
        PaneId::new(id)
    }

    #[test]
    fn split_adds_new_panes() {
        let mut layout = LayoutTree::new(p(1));
        assert!(layout.split(p(1), SplitDir::Horizontal, p(2)));
        assert!(layout.split(p(2), SplitDir::Vertical, p(3)));
        assert_eq!(layout.panes(), vec![p(1), p(2), p(3)]);
    }

    #[test]
    fn close_promotes_sibling() {
        let mut layout = LayoutTree::new(p(1));
        assert!(layout.split(p(1), SplitDir::Horizontal, p(2)));
        let right = p(2);
        assert!(layout.split(right, SplitDir::Vertical, p(3)));
        let bottom = p(3);
        assert_eq!(bottom, p(3));
        assert_eq!(layout.close(right), Some(p(3)));
        assert_eq!(layout.panes(), vec![p(1), p(3)]);
    }

    #[test]
    fn neighbor_follows_geometry() {
        let mut layout = LayoutTree::new(p(1));
        assert!(layout.split(p(1), SplitDir::Horizontal, p(2)));
        let right = p(2);
        assert!(layout.split(right, SplitDir::Vertical, p(3)));
        let bottom_right = p(3);
        let area = Rect::new(0, 0, 100, 40);
        assert_eq!(layout.neighbor(p(1), FocusDir::Right, area), Some(right));
        assert_eq!(
            layout.neighbor(right, FocusDir::Down, area),
            Some(bottom_right)
        );
        assert_eq!(
            layout.neighbor(bottom_right, FocusDir::Left, area),
            Some(p(1))
        );
    }

    #[test]
    fn compute_rects_has_no_gap_for_three_splits() {
        let mut layout = LayoutTree::new(p(1));
        assert!(layout.split(p(1), SplitDir::Horizontal, p(2)));
        let right = p(2);
        assert!(layout.split(right, SplitDir::Horizontal, p(3)));
        let rects = layout.compute_rects(Rect::new(0, 0, 101, 25));
        assert_eq!(rects.len(), 3);
        let total_width: u16 = rects.iter().map(|(_, rect)| rect.width).sum();
        assert_eq!(total_width, 101);
        assert!(rects.iter().all(|(_, rect)| rect.height == 25));
    }

    #[test]
    fn resize_ratio_updates_nearest_matching_ancestor() {
        let mut layout = LayoutTree::new(p(1));
        assert!(layout.split(p(1), SplitDir::Horizontal, p(2)));
        assert!(layout.split(p(2), SplitDir::Vertical, p(3)));

        assert!(layout.resize_ratio(p(3), FocusDir::Up, 0.2));
        let rects = layout.compute_rects(Rect::new(0, 0, 100, 40));
        let right_top = rects
            .iter()
            .find(|(pane, _)| *pane == p(2))
            .map(|(_, rect)| *rect)
            .expect("pane 2 rect");
        let right_bottom = rects
            .iter()
            .find(|(pane, _)| *pane == p(3))
            .map(|(_, rect)| *rect)
            .expect("pane 3 rect");

        assert_eq!(right_top, Rect::new(50, 0, 50, 12));
        assert_eq!(right_bottom, Rect::new(50, 12, 50, 28));
    }

    #[test]
    fn resize_ratio_clamps() {
        let mut layout = LayoutTree::new(p(1));
        assert!(layout.split(p(1), SplitDir::Horizontal, p(2)));

        assert!(layout.resize_ratio(p(1), FocusDir::Right, 2.0));
        let rects = layout.compute_rects(Rect::new(0, 0, 100, 20));
        let left = rects
            .iter()
            .find(|(pane, _)| *pane == p(1))
            .map(|(_, rect)| *rect)
            .expect("pane 1 rect");
        assert_eq!(left.width, 90);

        assert!(layout.resize_ratio(p(1), FocusDir::Left, 2.0));
        let rects = layout.compute_rects(Rect::new(0, 0, 100, 20));
        let left = rects
            .iter()
            .find(|(pane, _)| *pane == p(1))
            .map(|(_, rect)| *rect)
            .expect("pane 1 rect");
        assert_eq!(left.width, 10);
    }

    #[test]
    fn tab_compute_rects_uses_zoomed_pane_only() {
        let mut layout = LayoutTree::new(p(1));
        assert!(layout.split(p(1), SplitDir::Horizontal, p(2)));
        let mut tab = Tab {
            id: TabId::new(1),
            title: "1".to_string(),
            layout,
            focused: p(2),
            zoomed: None,
        };

        assert_eq!(tab.compute_rects(Rect::new(0, 0, 100, 20)).len(), 2);
        tab.toggle_zoom();
        assert_eq!(
            tab.compute_rects(Rect::new(0, 0, 100, 20)),
            vec![(p(2), Rect::new(0, 0, 100, 20))]
        );
        tab.toggle_zoom();
        assert_eq!(tab.compute_rects(Rect::new(0, 0, 100, 20)).len(), 2);
    }

    #[test]
    fn rollup_prioritizes_by_urgency() {
        assert_eq!(
            rollup(&[AgentState::Idle, AgentState::Working]),
            AgentState::Working
        );
        assert_eq!(
            rollup(&[AgentState::Working, AgentState::Done, AgentState::Blocked]),
            AgentState::Blocked
        );
        assert_eq!(
            rollup(&[AgentState::Working, AgentState::Done]),
            AgentState::Done
        );
        assert_eq!(rollup(&[]), AgentState::Idle);
    }

    #[test]
    fn agent_state_urgency_orders_blocked_highest() {
        assert!(AgentState::Blocked.urgency() > AgentState::Done.urgency());
        assert!(AgentState::Done.urgency() > AgentState::Working.urgency());
        assert!(AgentState::Working.urgency() > AgentState::Idle.urgency());
    }

    #[test]
    fn agent_state_parses_from_str_case_insensitively() {
        assert_eq!("Working".parse::<AgentState>(), Ok(AgentState::Working));
        assert_eq!("BLOCKED".parse::<AgentState>(), Ok(AgentState::Blocked));
        assert_eq!("done".parse::<AgentState>(), Ok(AgentState::Done));
        assert_eq!("idle".parse::<AgentState>(), Ok(AgentState::Idle));
        assert!("nonsense".parse::<AgentState>().is_err());
    }

    #[test]
    fn agent_info_default_is_idle_shell() {
        let info = AgentInfo::default();
        assert_eq!(info.state, AgentState::Idle);
        assert_eq!(info.kind, AgentKind::Shell);
    }
}
