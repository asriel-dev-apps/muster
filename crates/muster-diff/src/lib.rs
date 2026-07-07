use std::cell::RefCell;
use std::cmp::min;
use std::fs;
use std::path::{Path, PathBuf};

use git2::{
    ApplyLocation, ApplyOptions, Delta, DiffDelta, DiffLine as GitDiffLine, DiffOptions,
    ObjectType, Repository,
};
use ratatui::style::{Color, Style};
use syntect::easy::HighlightLines;
use syntect::highlighting::ThemeSet;
use syntect::parsing::SyntaxSet;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DiffError {
    #[error("git error: {0}")]
    Git(#[from] git2::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("file not found in diff: {0}")]
    FileNotFound(String),
    #[error("hunk {hunk} not found in {path}")]
    HunkNotFound { path: String, hunk: usize },
    #[error("path is outside repository workdir: {0}")]
    OutsideWorkdir(String),
}

pub type Result<T> = std::result::Result<T, DiffError>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiffTarget {
    WorkingTree,
    Staged,
    Rev(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
}

impl FileStatus {
    pub fn marker(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Renamed => "R",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub hunks: Vec<Hunk>,
    pub binary: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hunk {
    pub header: String,
    pub old_range: (u32, u32),
    pub new_range: (u32, u32),
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiffLine {
    Context(String, u32, u32),
    Add(String, u32),
    Del(String, u32),
}

impl DiffLine {
    pub fn text(&self) -> &str {
        match self {
            Self::Context(text, _, _) | Self::Add(text, _) | Self::Del(text, _) => text,
        }
    }

    fn patch_prefix(&self) -> char {
        match self {
            Self::Context(_, _, _) => ' ',
            Self::Add(_, _) => '+',
            Self::Del(_, _) => '-',
        }
    }
}

pub struct DiffEngine {
    repo: Repository,
}

impl DiffEngine {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let repo = Repository::discover(path.as_ref())?;
        if repo.is_bare() {
            return Ok(Self { repo });
        }
        Ok(Self { repo })
    }

    pub fn try_open(path: impl AsRef<Path>) -> std::result::Result<Self, git2::Error> {
        Repository::discover(path.as_ref()).map(|repo| Self { repo })
    }

    pub fn diff(&self, target: &DiffTarget) -> Result<Vec<FileDiff>> {
        if self.repo.is_bare() {
            return Ok(Vec::new());
        }
        let mut options = default_diff_options();
        let diff = match target {
            DiffTarget::WorkingTree => {
                let head_tree = self.head_tree().ok();
                self.repo
                    .diff_tree_to_workdir_with_index(head_tree.as_ref(), Some(&mut options))?
            }
            DiffTarget::Staged => {
                let head_tree = self.head_tree().ok();
                self.repo
                    .diff_tree_to_index(head_tree.as_ref(), None, Some(&mut options))?
            }
            DiffTarget::Rev(rev) => {
                let object = self.repo.revparse_single(rev)?;
                let tree = object.peel_to_tree()?;
                self.repo
                    .diff_tree_to_workdir_with_index(Some(&tree), Some(&mut options))?
            }
        };
        collect_file_diffs(&diff)
    }

    pub fn stage_hunk(&self, path: &str, hunk_idx: usize) -> Result<()> {
        let files = self.diff(&DiffTarget::WorkingTree)?;
        let file = find_file(&files, path)?;
        if file.status == FileStatus::Added
            && file.old_path.is_none()
            && let Some(workdir) = self.repo.workdir()
        {
            let full = workdir.join(path);
            if full.exists() {
                let mut index = self.repo.index()?;
                index.add_path(Path::new(path))?;
                index.write()?;
                return Ok(());
            }
        }
        let hunk = file
            .hunks
            .get(hunk_idx)
            .ok_or_else(|| DiffError::HunkNotFound {
                path: path.to_string(),
                hunk: hunk_idx,
            })?;
        let patch = build_patch(file, hunk, false);
        self.apply_patch_to_index(&patch)
    }

    pub fn unstage_hunk(&self, path: &str, hunk_idx: usize) -> Result<()> {
        let files = self.diff(&DiffTarget::Staged)?;
        let file = find_file(&files, path)?;
        let hunk = file
            .hunks
            .get(hunk_idx)
            .ok_or_else(|| DiffError::HunkNotFound {
                path: path.to_string(),
                hunk: hunk_idx,
            })?;
        let patch = build_patch(file, hunk, true);
        self.apply_patch_to_index(&patch)
    }

    pub fn discard_hunk(&self, path: &str, hunk_idx: usize) -> Result<()> {
        let files = self.diff(&DiffTarget::WorkingTree)?;
        let file = find_file(&files, path)?;
        if file.status == FileStatus::Added && file.old_path.is_none() {
            let workdir = self
                .repo
                .workdir()
                .ok_or_else(|| DiffError::OutsideWorkdir(path.to_string()))?;
            let full = workdir.join(path);
            if full.exists() {
                fs::remove_file(full)?;
                return Ok(());
            }
        }
        let hunk = file
            .hunks
            .get(hunk_idx)
            .ok_or_else(|| DiffError::HunkNotFound {
                path: path.to_string(),
                hunk: hunk_idx,
            })?;
        let patch = build_patch(file, hunk, true);
        let diff = git2::Diff::from_buffer(patch.as_bytes())?;
        self.repo.apply(
            &diff,
            ApplyLocation::WorkDir,
            Some(&mut ApplyOptions::new()),
        )?;
        Ok(())
    }

    pub fn repo_workdir(&self) -> Option<PathBuf> {
        self.repo.workdir().map(Path::to_path_buf)
    }

    fn head_tree(&self) -> std::result::Result<git2::Tree<'_>, git2::Error> {
        let head = self.repo.head()?;
        head.peel(ObjectType::Tree)?.peel_to_tree()
    }

    fn apply_patch_to_index(&self, patch: &str) -> Result<()> {
        let diff = git2::Diff::from_buffer(patch.as_bytes())?;
        self.repo
            .apply(&diff, ApplyLocation::Index, Some(&mut ApplyOptions::new()))?;
        Ok(())
    }
}

fn default_diff_options() -> DiffOptions {
    let mut options = DiffOptions::new();
    options
        .context_lines(3)
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true)
        .include_typechange(true);
    options
}

fn find_file<'a>(files: &'a [FileDiff], path: &str) -> Result<&'a FileDiff> {
    files
        .iter()
        .find(|file| file.path == path || file.old_path.as_deref() == Some(path))
        .ok_or_else(|| DiffError::FileNotFound(path.to_string()))
}

fn collect_file_diffs(diff: &git2::Diff<'_>) -> Result<Vec<FileDiff>> {
    #[derive(Default)]
    struct State {
        files: Vec<FileDiff>,
        current_file: Option<usize>,
        current_hunk: Option<usize>,
    }
    let state = RefCell::new(State::default());

    diff.foreach(
        &mut |delta, _| {
            let mut state = state.borrow_mut();
            state.files.push(file_from_delta(delta));
            state.current_file = Some(state.files.len() - 1);
            state.current_hunk = None;
            true
        },
        Some(&mut |_delta, _| {
            let mut state = state.borrow_mut();
            if let Some(index) = state.current_file {
                state.files[index].binary = true;
            }
            true
        }),
        Some(&mut |_delta, hunk| {
            let mut state = state.borrow_mut();
            if let Some(file_idx) = state.current_file {
                let header = String::from_utf8_lossy(hunk.header()).into_owned();
                state.files[file_idx].hunks.push(Hunk {
                    header,
                    old_range: (hunk.old_start(), hunk.old_lines()),
                    new_range: (hunk.new_start(), hunk.new_lines()),
                    lines: Vec::new(),
                });
                state.current_hunk = Some(state.files[file_idx].hunks.len() - 1);
            }
            true
        }),
        Some(&mut |_delta, _hunk, line| {
            let mut state = state.borrow_mut();
            if let (Some(file_idx), Some(hunk_idx)) = (state.current_file, state.current_hunk)
                && let Some(diff_line) = diff_line_from_git(line)
            {
                state.files[file_idx].hunks[hunk_idx].lines.push(diff_line);
            }
            true
        }),
    )?;

    let mut files = state.into_inner().files;
    files.retain(|file| file.binary || !file.hunks.is_empty());
    Ok(files)
}

fn file_from_delta(delta: DiffDelta<'_>) -> FileDiff {
    let path = path_from_delta(&delta);
    let old_path = delta
        .old_file()
        .path()
        .map(path_to_string)
        .filter(|old| old != &path);
    FileDiff {
        path,
        old_path,
        status: status_from_delta(delta.status()),
        hunks: Vec::new(),
        binary: false,
    }
}

fn path_from_delta(delta: &DiffDelta<'_>) -> String {
    delta
        .new_file()
        .path()
        .or_else(|| delta.old_file().path())
        .map(path_to_string)
        .unwrap_or_default()
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn status_from_delta(status: Delta) -> FileStatus {
    match status {
        Delta::Added | Delta::Untracked => FileStatus::Added,
        Delta::Deleted => FileStatus::Deleted,
        Delta::Renamed | Delta::Copied => FileStatus::Renamed,
        _ => FileStatus::Modified,
    }
}

fn diff_line_from_git(line: GitDiffLine<'_>) -> Option<DiffLine> {
    let content = String::from_utf8_lossy(line.content()).into_owned();
    match line.origin() {
        ' ' => Some(DiffLine::Context(
            content,
            line.old_lineno().unwrap_or(0),
            line.new_lineno().unwrap_or(0),
        )),
        '+' => Some(DiffLine::Add(content, line.new_lineno().unwrap_or(0))),
        '-' => Some(DiffLine::Del(content, line.old_lineno().unwrap_or(0))),
        _ => None,
    }
}

fn build_patch(file: &FileDiff, hunk: &Hunk, reverse: bool) -> String {
    let old_path = file.old_path.as_deref().unwrap_or(&file.path);
    let new_path = &file.path;
    let (from, to) = if reverse {
        (format!("b/{new_path}"), format!("a/{old_path}"))
    } else {
        (format!("a/{old_path}"), format!("b/{new_path}"))
    };
    let mut patch = String::new();
    if reverse {
        patch.push_str(&format!("diff --git b/{new_path} a/{old_path}\n"));
    } else {
        patch.push_str(&format!("diff --git a/{old_path} b/{new_path}\n"));
    }
    match (file.status, reverse) {
        (FileStatus::Added, false) => {
            patch.push_str("--- /dev/null\n");
            patch.push_str(&format!("+++ b/{new_path}\n"));
        }
        (FileStatus::Added, true) => {
            patch.push_str(&format!("--- b/{new_path}\n"));
            patch.push_str("+++ /dev/null\n");
        }
        (FileStatus::Deleted, false) => {
            patch.push_str(&format!("--- a/{old_path}\n"));
            patch.push_str("+++ /dev/null\n");
        }
        (FileStatus::Deleted, true) => {
            patch.push_str("--- /dev/null\n");
            patch.push_str(&format!("+++ a/{old_path}\n"));
        }
        _ => {
            patch.push_str(&format!("--- {from}\n"));
            patch.push_str(&format!("+++ {to}\n"));
        }
    }

    let header = if reverse {
        format!(
            "@@ -{},{} +{},{} @@\n",
            hunk.new_range.0, hunk.new_range.1, hunk.old_range.0, hunk.old_range.1
        )
    } else {
        normalize_hunk_header(&hunk.header, hunk)
    };
    patch.push_str(&header);
    for line in &hunk.lines {
        let (prefix, text): (char, &str) = if reverse {
            match line {
                DiffLine::Context(text, _, _) => (' ', text.as_str()),
                DiffLine::Add(text, _) => ('-', text.as_str()),
                DiffLine::Del(text, _) => ('+', text.as_str()),
            }
        } else {
            (line.patch_prefix(), line.text())
        };
        patch.push(prefix);
        patch.push_str(text);
        if !text.ends_with('\n') {
            patch.push('\n');
        }
    }
    patch
}

fn normalize_hunk_header(header: &str, hunk: &Hunk) -> String {
    if header.starts_with("@@") {
        if header.ends_with('\n') {
            header.to_string()
        } else {
            format!("{header}\n")
        }
    } else {
        format!(
            "@@ -{},{} +{},{} @@\n",
            hunk.old_range.0, hunk.old_range.1, hunk.new_range.0, hunk.new_range.1
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WordPart {
    Equal(String),
    Changed(String),
}

pub fn word_diff(old: &str, new: &str) -> (Vec<WordPart>, Vec<WordPart>) {
    let old_chars = old.chars().collect::<Vec<_>>();
    let new_chars = new.chars().collect::<Vec<_>>();
    let mut prefix = 0;
    while prefix < old_chars.len()
        && prefix < new_chars.len()
        && old_chars[prefix] == new_chars[prefix]
    {
        prefix += 1;
    }
    let mut old_suffix = old_chars.len();
    let mut new_suffix = new_chars.len();
    while old_suffix > prefix
        && new_suffix > prefix
        && old_chars[old_suffix - 1] == new_chars[new_suffix - 1]
    {
        old_suffix -= 1;
        new_suffix -= 1;
    }
    (
        parts_from_ranges(&old_chars, prefix, old_suffix),
        parts_from_ranges(&new_chars, prefix, new_suffix),
    )
}

fn parts_from_ranges(chars: &[char], prefix: usize, suffix_start: usize) -> Vec<WordPart> {
    let mut parts = Vec::new();
    if prefix > 0 {
        parts.push(WordPart::Equal(chars[..prefix].iter().collect()));
    }
    if suffix_start > prefix {
        parts.push(WordPart::Changed(
            chars[prefix..suffix_start].iter().collect(),
        ));
    }
    if suffix_start < chars.len() {
        parts.push(WordPart::Equal(chars[suffix_start..].iter().collect()));
    }
    parts
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SideBySideLine {
    pub left_no: Option<u32>,
    pub left: Option<String>,
    pub right_no: Option<u32>,
    pub right: Option<String>,
    pub changed: bool,
}

pub fn side_by_side_pairs(hunk: &Hunk) -> Vec<SideBySideLine> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < hunk.lines.len() {
        match &hunk.lines[index] {
            DiffLine::Context(text, old, new) => {
                out.push(SideBySideLine {
                    left_no: Some(*old),
                    left: Some(text.clone()),
                    right_no: Some(*new),
                    right: Some(text.clone()),
                    changed: false,
                });
                index += 1;
            }
            DiffLine::Del(_, _) => {
                let del_start = index;
                while index < hunk.lines.len() && matches!(hunk.lines[index], DiffLine::Del(_, _)) {
                    index += 1;
                }
                let add_start = index;
                while index < hunk.lines.len() && matches!(hunk.lines[index], DiffLine::Add(_, _)) {
                    index += 1;
                }
                push_change_pairs(
                    &hunk.lines[del_start..add_start],
                    &hunk.lines[add_start..index],
                    &mut out,
                );
            }
            DiffLine::Add(_, _) => {
                let add_start = index;
                while index < hunk.lines.len() && matches!(hunk.lines[index], DiffLine::Add(_, _)) {
                    index += 1;
                }
                push_change_pairs(&[], &hunk.lines[add_start..index], &mut out);
            }
        }
    }
    out
}

fn push_change_pairs(dels: &[DiffLine], adds: &[DiffLine], out: &mut Vec<SideBySideLine>) {
    let count = dels.len().max(adds.len());
    for idx in 0..count {
        let del = dels.get(idx);
        let add = adds.get(idx);
        out.push(SideBySideLine {
            left_no: del.and_then(|line| match line {
                DiffLine::Del(_, no) => Some(*no),
                _ => None,
            }),
            left: del.map(|line| line.text().to_string()),
            right_no: add.and_then(|line| match line {
                DiffLine::Add(_, no) => Some(*no),
                _ => None,
            }),
            right: add.map(|line| line.text().to_string()),
            changed: true,
        });
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewMode {
    Unified,
    SideBySide,
    Auto,
}

impl ViewMode {
    pub fn next(self) -> Self {
        match self {
            Self::Unified => Self::SideBySide,
            Self::SideBySide => Self::Auto,
            Self::Auto => Self::Unified,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenderLine {
    pub text: String,
    pub style: Style,
}

pub struct SyntaxHighlighter {
    syntax: SyntaxSet,
    themes: ThemeSet,
}

impl Default for SyntaxHighlighter {
    fn default() -> Self {
        Self {
            syntax: SyntaxSet::load_defaults_newlines(),
            themes: ThemeSet::load_defaults(),
        }
    }
}

impl SyntaxHighlighter {
    pub fn highlight_line(&self, path: &str, line: &str, fallback: Style) -> Vec<(String, Style)> {
        let Some(syntax) = self.syntax.find_syntax_for_file(path).ok().flatten() else {
            return vec![(line.to_string(), fallback)];
        };
        let Some(theme) = self
            .themes
            .themes
            .get("InspiredGitHub")
            .or_else(|| self.themes.themes.values().next())
        else {
            return vec![(line.to_string(), fallback)];
        };
        let mut highlighter = HighlightLines::new(syntax, theme);
        highlighter
            .highlight_line(line, &self.syntax)
            .map(|ranges| {
                ranges
                    .into_iter()
                    .map(|(style, text)| {
                        let fg =
                            Color::Rgb(style.foreground.r, style.foreground.g, style.foreground.b);
                        (text.to_string(), fallback.fg(fg))
                    })
                    .collect()
            })
            .unwrap_or_else(|_| vec![(line.to_string(), fallback)])
    }
}

pub fn hunk_count(files: &[FileDiff]) -> usize {
    files.iter().map(|file| file.hunks.len()).sum()
}

pub fn file_hunk_offsets(files: &[FileDiff]) -> Vec<(usize, usize)> {
    let mut offsets = Vec::new();
    for (file_idx, file) in files.iter().enumerate() {
        for hunk_idx in 0..file.hunks.len() {
            offsets.push((file_idx, hunk_idx));
        }
    }
    offsets
}

pub fn clamp_selection(file_idx: &mut usize, hunk_idx: &mut usize, files: &[FileDiff]) {
    if files.is_empty() {
        *file_idx = 0;
        *hunk_idx = 0;
        return;
    }
    *file_idx = min(*file_idx, files.len() - 1);
    *hunk_idx = min(*hunk_idx, files[*file_idx].hunks.len().saturating_sub(1));
}

#[cfg(test)]
mod tests {
    use super::*;
    use git2::{IndexAddOption, Signature};
    use tempfile::TempDir;

    struct RepoFixture {
        _tmp: TempDir,
        repo: Repository,
        root: PathBuf,
    }

    impl RepoFixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().expect("tempdir");
            let repo = Repository::init(tmp.path()).expect("init");
            repo.config()
                .expect("config")
                .set_str("user.name", "muster test")
                .expect("name");
            repo.config()
                .expect("config")
                .set_str("user.email", "muster@example.invalid")
                .expect("email");
            let root = tmp.path().to_path_buf();
            Self {
                _tmp: tmp,
                repo,
                root,
            }
        }

        fn write(&self, path: &str, text: &str) {
            let full = self.root.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).expect("mkdir");
            }
            fs::write(full, text).expect("write");
        }

        fn remove(&self, path: &str) {
            fs::remove_file(self.root.join(path)).expect("remove");
        }

        fn commit_all(&self, message: &str) {
            let mut index = self.repo.index().expect("index");
            index
                .add_all(["*"], IndexAddOption::DEFAULT, None)
                .expect("add");
            index.write().expect("write index");
            let tree_id = index.write_tree().expect("tree");
            let tree = self.repo.find_tree(tree_id).expect("find tree");
            let sig = Signature::now("muster test", "muster@example.invalid").expect("sig");
            let parents = self
                .repo
                .head()
                .ok()
                .and_then(|head| head.target())
                .and_then(|oid| self.repo.find_commit(oid).ok())
                .into_iter()
                .collect::<Vec<_>>();
            let parent_refs = parents.iter().collect::<Vec<_>>();
            self.repo
                .commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
                .expect("commit");
        }

        fn engine(&self) -> DiffEngine {
            DiffEngine::open(&self.root).expect("engine")
        }
    }

    #[test]
    fn lists_changed_files_and_statuses() {
        let fixture = RepoFixture::new();
        fixture.write("a.txt", "one\n");
        fixture.write("d.txt", "bye\n");
        fixture.commit_all("base");
        fixture.write("a.txt", "one\ntwo\n");
        fixture.write("new.txt", "new\n");
        fixture.remove("d.txt");

        let diff = fixture
            .engine()
            .diff(&DiffTarget::WorkingTree)
            .expect("diff");
        assert!(
            diff.iter()
                .any(|file| file.path == "a.txt" && file.status == FileStatus::Modified)
        );
        assert!(
            diff.iter()
                .any(|file| file.path == "new.txt" && file.status == FileStatus::Added)
        );
        assert!(
            diff.iter()
                .any(|file| file.path == "d.txt" && file.status == FileStatus::Deleted)
        );
    }

    #[test]
    fn splits_multiple_hunks() {
        let fixture = RepoFixture::new();
        fixture.write("a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n");
        fixture.commit_all("base");
        fixture.write("a.txt", "one\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\ntwelve\n");
        let diff = fixture
            .engine()
            .diff(&DiffTarget::WorkingTree)
            .expect("diff");
        let file = diff.iter().find(|file| file.path == "a.txt").expect("file");
        assert!(file.hunks.len() >= 2, "{file:#?}");
    }

    #[test]
    fn stage_and_unstage_hunk_moves_between_diffs() {
        let fixture = RepoFixture::new();
        fixture.write("a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n");
        fixture.commit_all("base");
        fixture.write("a.txt", "one\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\ntwelve\n");
        let engine = fixture.engine();
        engine.stage_hunk("a.txt", 0).expect("stage hunk");
        let working = engine.diff(&DiffTarget::WorkingTree).expect("working");
        let staged = engine.diff(&DiffTarget::Staged).expect("staged");
        assert!(staged.iter().any(|file| file.path == "a.txt"));
        assert!(working.iter().any(|file| file.path == "a.txt"));
        engine.unstage_hunk("a.txt", 0).expect("unstage hunk");
        let staged = engine.diff(&DiffTarget::Staged).expect("staged after");
        assert!(staged.is_empty());
    }

    #[test]
    fn discard_hunk_restores_worktree_content() {
        let fixture = RepoFixture::new();
        fixture.write("a.txt", "one\n");
        fixture.commit_all("base");
        fixture.write("a.txt", "two\n");
        fixture.engine().discard_hunk("a.txt", 0).expect("discard");
        assert_eq!(
            fs::read_to_string(fixture.root.join("a.txt")).expect("read"),
            "one\n"
        );
    }

    #[test]
    fn untracked_file_is_add_with_all_lines() {
        let fixture = RepoFixture::new();
        fixture.write("base.txt", "base\n");
        fixture.commit_all("base");
        fixture.write("new.txt", "a\nb\n");
        let diff = fixture
            .engine()
            .diff(&DiffTarget::WorkingTree)
            .expect("diff");
        let file = diff
            .iter()
            .find(|file| file.path == "new.txt")
            .expect("new");
        assert_eq!(file.status, FileStatus::Added);
        assert_eq!(
            file.hunks
                .iter()
                .flat_map(|h| &h.lines)
                .filter(|line| matches!(line, DiffLine::Add(_, _)))
                .count(),
            2
        );
    }

    #[test]
    fn headless_and_non_repo_fallbacks_are_non_fatal() {
        let fixture = RepoFixture::new();
        fixture.write("new.txt", "a\n");
        let diff = fixture
            .engine()
            .diff(&DiffTarget::WorkingTree)
            .expect("diff");
        assert!(diff.iter().any(|file| file.path == "new.txt"));

        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(DiffEngine::try_open(tmp.path()).is_err());
    }

    #[test]
    fn word_diff_marks_changed_middle() {
        let (old, new) = word_diff("hello brave world", "hello new world");
        assert_eq!(
            old,
            vec![
                WordPart::Equal("hello ".to_string()),
                WordPart::Changed("brave".to_string()),
                WordPart::Equal(" world".to_string()),
            ]
        );
        assert_eq!(new[1], WordPart::Changed("new".to_string()));
    }

    #[test]
    fn side_by_side_pairs_delete_and_add_runs() {
        let hunk = Hunk {
            header: "@@ -1,2 +1,2 @@\n".to_string(),
            old_range: (1, 2),
            new_range: (1, 2),
            lines: vec![
                DiffLine::Del("old\n".to_string(), 1),
                DiffLine::Add("new\n".to_string(), 1),
                DiffLine::Context("same\n".to_string(), 2, 2),
            ],
        };
        let pairs = side_by_side_pairs(&hunk);
        assert_eq!(pairs.len(), 2);
        assert!(pairs[0].changed);
        assert_eq!(pairs[0].left.as_deref(), Some("old\n"));
        assert_eq!(pairs[0].right.as_deref(), Some("new\n"));
    }
}
