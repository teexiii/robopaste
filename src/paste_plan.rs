//! Pure paste decisions: no Win32, no filesystem access.
//!
//! This is the lexical safety layer. `path_safety` (filesystem identities) is
//! the other layer; both must agree before robocopy is allowed to run, because
//! `/MOVE` deletes sources and a destination inside the source recurses
//! without end. `path_safety` also classifies each source as folder or file.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteMode {
    Copy,
    Move,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Folder,
    File,
}

/// One clipboard entry with its kind, as classified by `path_safety`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub path: PathBuf,
    pub kind: SourceKind,
}

impl Source {
    pub fn folder(path: impl Into<PathBuf>) -> Source {
        Source { path: path.into(), kind: SourceKind::Folder }
    }

    pub fn file(path: impl Into<PathBuf>) -> Source {
        Source { path: path.into(), kind: SourceKind::File }
    }
}

/// One robocopy invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// Whole tree: `src` is copied into `dest` (= dest dir + folder name).
    Folder { src: PathBuf, dest: PathBuf },
    /// Top-level files `names` of `src_dir` copied into `dest_dir` (no recursion).
    Files { src_dir: PathBuf, dest_dir: PathBuf, names: Vec<OsString> },
}

impl Job {
    /// Short text for the failure summary in the runner console.
    pub fn label(&self) -> String {
        match self {
            Job::Folder { src, .. } => src.display().to_string(),
            Job::Files { src_dir, names, .. } => format!("{} file(s) from {}", names.len(), src_dir.display()),
        }
    }
}

/// Upper bound on the summed file-name length of one `Job::Files`, so a large
/// selection is split into several robocopy calls instead of overflowing the
/// 32767-character command line.
pub const MAX_FILE_NAMES_CHARS: usize = 8000;

/// Why a paste is handed back to Explorer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    NoSources,
    /// Only files on the clipboard: Explorer's own copy is fine for those.
    NoFolder,
    /// A source is a drive root or otherwise has no name (or a file no parent).
    NoFileName,
    /// A `\\?\` path was supplied; robocopy rejects those (error 53).
    VerbatimPath,
    /// Pasting into the source's own parent (Explorer makes "name - Copy").
    IntoOwnParent,
    /// Destination is the source or lies inside it.
    DestinationInsideSource,
    /// Two sources would land on the same destination name.
    DuplicateName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteDecision {
    Run(Vec<Job>),
    PassThrough(Reason),
}

/// Decide whether robopaste may take over this paste. One bad source hands the
/// whole paste back to Explorer. At least one folder is required; files ride
/// along, grouped per parent folder into `Job::Files` after the folder jobs.
pub fn plan_paste(sources: &[Source], dest_dir: &Path, _mode: PasteMode) -> PasteDecision {
    if sources.is_empty() {
        return PasteDecision::PassThrough(Reason::NoSources);
    }
    if !sources.iter().any(|s| s.kind == SourceKind::Folder) {
        return PasteDecision::PassThrough(Reason::NoFolder);
    }
    if is_verbatim(dest_dir) || sources.iter().any(|s| is_verbatim(&s.path)) {
        return PasteDecision::PassThrough(Reason::VerbatimPath);
    }
    let dest_parts = normalize(dest_dir);
    let mut jobs: Vec<Job> = Vec::with_capacity(sources.len());
    // Files grouped by parent folder: (normalized parent, parent as given, names).
    let mut file_groups: Vec<(Vec<String>, PathBuf, Vec<OsString>)> = Vec::new();
    let mut seen_names: Vec<String> = Vec::new();
    for source in sources {
        let src = &source.path;
        let Some(name) = src.file_name() else {
            return PasteDecision::PassThrough(Reason::NoFileName);
        };
        let src_parts = normalize(src);
        // Component-wise prefix test: `D:\ab` is not inside `D:\a`.
        if dest_parts.starts_with(&src_parts) {
            return PasteDecision::PassThrough(Reason::DestinationInsideSource);
        }
        let dest = dest_dir.join(name);
        if normalize(&dest) == src_parts {
            return PasteDecision::PassThrough(Reason::IntoOwnParent);
        }
        let key = name.to_string_lossy().to_lowercase();
        if seen_names.contains(&key) {
            return PasteDecision::PassThrough(Reason::DuplicateName);
        }
        seen_names.push(key);
        match source.kind {
            SourceKind::Folder => jobs.push(Job::Folder { src: src.clone(), dest }),
            SourceKind::File => {
                let Some(parent) = src.parent().filter(|p| !p.as_os_str().is_empty()) else {
                    return PasteDecision::PassThrough(Reason::NoFileName);
                };
                let parent_parts = normalize(parent);
                match file_groups.iter_mut().find(|(k, _, _)| *k == parent_parts) {
                    Some((_, _, names)) => names.push(name.to_os_string()),
                    None => file_groups.push((parent_parts, parent.to_path_buf(), vec![name.to_os_string()])),
                }
            }
        }
    }
    for (_, src_dir, names) in file_groups {
        for chunk in chunk_names(names) {
            jobs.push(Job::Files { src_dir: src_dir.clone(), dest_dir: dest_dir.to_path_buf(), names: chunk });
        }
    }
    PasteDecision::Run(jobs)
}

/// Splits names into runs whose summed length (plus quotes and a space each)
/// stays under `MAX_FILE_NAMES_CHARS`; a single over-long name gets its own run.
fn chunk_names(names: Vec<OsString>) -> Vec<Vec<OsString>> {
    let mut chunks: Vec<Vec<OsString>> = Vec::new();
    let mut current: Vec<OsString> = Vec::new();
    let mut used = 0;
    for name in names {
        let cost = name.len() + 3;
        if !current.is_empty() && used + cost > MAX_FILE_NAMES_CHARS {
            chunks.push(std::mem::take(&mut current));
            used = 0;
        }
        used += cost;
        current.push(name);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Robocopy arguments for one job. Hard-coded flags; `/XJ` always accompanies
/// a move so a junction or symlink is skipped instead of followed (a followed
/// junction would be emptied by the move). A folder job recurses (`/E`) and
/// moves with `/MOVE`; a file job names its files as filters, does not recurse
/// and moves with `/MOV` (files only, the source folder stays).
pub fn robocopy_args(job: &Job, mode: PasteMode) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let recursive = match job {
        Job::Folder { src, dest } => {
            args.push(without_trailing_separator(src).into_os_string());
            args.push(without_trailing_separator(dest).into_os_string());
            true
        }
        Job::Files { src_dir, dest_dir, names } => {
            args.push(without_trailing_separator(src_dir).into_os_string());
            args.push(without_trailing_separator(dest_dir).into_os_string());
            args.extend(names.iter().cloned());
            false
        }
    };
    if recursive {
        args.push("/E".into());
    }
    for flag in ["/R:0", "/W:0", "/IT", "/MT:16"] {
        args.push(flag.into());
    }
    if mode == PasteMode::Move {
        args.push(if recursive { "/MOVE" } else { "/MOV" }.into());
        args.push("/XJ".into());
    }
    args
}

/// Robocopy exit codes below 8 are success variants; 8 and above, or negative
/// (process could not run), are failures.
pub fn exit_code_is_failure(code: i32) -> bool {
    !(0..8).contains(&code)
}

/// True when two paths denote the same location, lexically: case-insensitive,
/// `/` == `\`, trailing separators ignored, `\\?\` prefixes dropped.
pub fn paths_equal(a: &Path, b: &Path) -> bool {
    normalize(a) == normalize(b)
}

pub(crate) fn is_verbatim(path: &Path) -> bool {
    let s = path.to_string_lossy().replace('/', "\\");
    s.starts_with("\\\\?\\")
}

/// `PathBuf` re-assembled from its components: drops a trailing separator but
/// keeps a drive root such as `D:\` intact.
fn without_trailing_separator(path: &Path) -> PathBuf {
    path.components().collect()
}

/// Lower-cased components; verbatim prefixes removed; a UNC path keeps a
/// leading `\\` marker so `\\srv\x` differs from a local `srv\x`.
fn normalize(path: &Path) -> Vec<String> {
    let mut s = path.to_string_lossy().replace('/', "\\");
    let lower = s.to_lowercase();
    if lower.starts_with("\\\\?\\unc\\") {
        s = format!("\\\\{}", &s["\\\\?\\unc\\".len()..]);
    } else if lower.starts_with("\\\\?\\") {
        s = s["\\\\?\\".len()..].to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    if s.starts_with("\\\\") {
        parts.push("\\\\".to_string());
    }
    parts.extend(s.split('\\').filter(|c| !c.is_empty()).map(str::to_lowercase));
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn run(srcs: &[&str], dest: &str) -> PasteDecision {
        let v: Vec<Source> = srcs.iter().map(|s| Source::folder(*s)).collect();
        plan_paste(&v, Path::new(dest), PasteMode::Copy)
    }

    fn folder_job(src: &str, dest: &str) -> Job {
        Job::Folder { src: p(src), dest: p(dest) }
    }

    fn args_text(job: &Job, mode: PasteMode) -> Vec<String> {
        robocopy_args(job, mode).iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn copy_into_other_folder_makes_one_job_without_move_flags() {
        let PasteDecision::Run(jobs) = run(&[r"C:\a\F"], r"D:\x") else { panic!("expected Run") };
        assert_eq!(jobs, vec![folder_job(r"C:\a\F", r"D:\x\F")]);
        let a = args_text(&jobs[0], PasteMode::Copy);
        assert_eq!(a, [r"C:\a\F", r"D:\x\F", "/E", "/R:0", "/W:0", "/IT", "/MT:16"]);
    }

    #[test]
    fn move_adds_move_and_xj_and_copy_has_neither() {
        let job = folder_job(r"C:\a\F", r"D:\x\F");
        let m = args_text(&job, PasteMode::Move);
        assert_eq!(&m[m.len() - 2..], ["/MOVE", "/XJ"]);
        let c = args_text(&job, PasteMode::Copy);
        assert!(!c.iter().any(|a| a == "/MOVE" || a == "/XJ"));
    }

    #[test]
    fn trailing_separators_are_not_passed_to_robocopy() {
        let job = folder_job(r"C:\a\F\", r"D:\x\F\");
        let a = args_text(&job, PasteMode::Copy);
        assert_eq!(&a[..2], [r"C:\a\F", r"D:\x\F"]);
    }

    #[test]
    fn verbatim_prefix_is_ignored_when_comparing() {
        assert!(paths_equal(Path::new(r"\\?\C:\a\F"), Path::new(r"C:\a\F")));
        assert!(paths_equal(Path::new(r"\\?\UNC\srv\sh\F"), Path::new(r"\\srv\sh\F")));
        assert!(!paths_equal(Path::new(r"\\srv\sh\F"), Path::new(r"srv\sh\F")));
    }

    #[test]
    fn verbatim_source_or_destination_is_handed_back() {
        assert_eq!(run(&[r"\\?\C:\a\F"], r"D:\x"), PasteDecision::PassThrough(Reason::VerbatimPath));
        assert_eq!(run(&[r"C:\a\F"], r"\\?\D:\x"), PasteDecision::PassThrough(Reason::VerbatimPath));
    }

    #[test]
    fn paste_into_own_parent_is_handed_back() {
        assert_eq!(run(&[r"C:\a\F"], r"C:\a"), PasteDecision::PassThrough(Reason::IntoOwnParent));
    }

    #[test]
    fn destination_inside_source_is_handed_back() {
        assert_eq!(run(&[r"C:\a\F"], r"C:\a\F\sub"), PasteDecision::PassThrough(Reason::DestinationInsideSource));
    }

    #[test]
    fn destination_equal_to_source_is_handed_back() {
        assert_eq!(run(&[r"C:\a\F"], r"C:\a\F"), PasteDecision::PassThrough(Reason::DestinationInsideSource));
    }

    #[test]
    fn sibling_sharing_a_name_prefix_is_not_inside_the_source() {
        assert!(matches!(run(&[r"C:\a\F"], r"C:\a\Foo"), PasteDecision::Run(_)));
    }

    #[test]
    fn case_and_separator_differences_are_equal() {
        assert_eq!(run(&["c:/A/f/"], r"C:\a\F\sub"), PasteDecision::PassThrough(Reason::DestinationInsideSource));
        assert_eq!(run(&["c:/A/f/"], r"C:\a"), PasteDecision::PassThrough(Reason::IntoOwnParent));
    }

    #[test]
    fn drive_root_source_is_handed_back() {
        assert_eq!(run(&[r"C:\"], r"D:\x"), PasteDecision::PassThrough(Reason::NoFileName));
    }

    #[test]
    fn duplicate_names_from_two_parents_are_handed_back() {
        assert_eq!(run(&[r"C:\a\F", r"C:\b\f"], r"D:\x"), PasteDecision::PassThrough(Reason::DuplicateName));
    }

    #[test]
    fn one_unsafe_source_hands_back_the_whole_paste() {
        assert_eq!(
            run(&[r"C:\a\F", r"C:\a\G"], r"C:\a\G\sub"),
            PasteDecision::PassThrough(Reason::DestinationInsideSource)
        );
    }

    #[test]
    fn several_sources_make_several_jobs_and_empty_input_is_handed_back() {
        let PasteDecision::Run(jobs) = run(&[r"C:\a\F", r"C:\b\G"], r"D:\x") else { panic!("expected Run") };
        assert_eq!(jobs.len(), 2);
        assert_eq!(run(&[], r"D:\x"), PasteDecision::PassThrough(Reason::NoSources));
    }

    fn mixed(srcs: &[Source], dest: &str) -> PasteDecision {
        plan_paste(srcs, Path::new(dest), PasteMode::Copy)
    }

    #[test]
    fn files_next_to_a_folder_become_one_file_job_per_parent_after_the_folders() {
        let srcs = [
            Source::file(r"C:\dl\a.iso"),
            Source::folder(r"C:\dl\F"),
            Source::file(r"C:\dl\b.zip"),
            Source::file(r"C:\other\c.txt"),
        ];
        let PasteDecision::Run(jobs) = mixed(&srcs, r"D:\bk") else { panic!("expected Run") };
        assert_eq!(
            jobs,
            vec![
                folder_job(r"C:\dl\F", r"D:\bk\F"),
                Job::Files { src_dir: p(r"C:\dl"), dest_dir: p(r"D:\bk"), names: vec!["a.iso".into(), "b.zip".into()] },
                Job::Files { src_dir: p(r"C:\other"), dest_dir: p(r"D:\bk"), names: vec!["c.txt".into()] },
            ]
        );
    }

    #[test]
    fn file_job_args_name_the_files_do_not_recurse_and_move_with_mov() {
        let job = Job::Files { src_dir: p(r"C:\dl\"), dest_dir: p(r"D:\bk"), names: vec!["a b.iso".into()] };
        let c = args_text(&job, PasteMode::Copy);
        assert_eq!(c, [r"C:\dl", r"D:\bk", "a b.iso", "/R:0", "/W:0", "/IT", "/MT:16"]);
        let m = args_text(&job, PasteMode::Move);
        assert_eq!(&m[m.len() - 2..], ["/MOV", "/XJ"]);
        assert!(!m.iter().any(|a| a == "/MOVE" || a == "/E"));
    }

    #[test]
    fn only_files_on_the_clipboard_is_handed_back() {
        let srcs = [Source::file(r"C:\dl\a.iso")];
        assert_eq!(mixed(&srcs, r"D:\bk"), PasteDecision::PassThrough(Reason::NoFolder));
    }

    #[test]
    fn a_file_pasted_into_its_own_parent_hands_back_the_whole_paste() {
        let srcs = [Source::folder(r"C:\x\F"), Source::file(r"C:\dl\a.iso")];
        assert_eq!(mixed(&srcs, r"C:\dl"), PasteDecision::PassThrough(Reason::IntoOwnParent));
    }

    #[test]
    fn a_file_and_a_folder_with_the_same_name_are_handed_back() {
        let srcs = [Source::folder(r"C:\a\x"), Source::file(r"C:\b\X")];
        assert_eq!(mixed(&srcs, r"D:\bk"), PasteDecision::PassThrough(Reason::DuplicateName));
    }

    #[test]
    fn many_files_are_split_into_jobs_under_the_name_budget() {
        let mut srcs = vec![Source::folder(r"C:\dl\F")];
        let name_len = 200;
        let count = 100;
        for i in 0..count {
            srcs.push(Source::file(format!(r"C:\dl\{:0>width$}", i, width = name_len)));
        }
        let PasteDecision::Run(jobs) = mixed(&srcs, r"D:\bk") else { panic!("expected Run") };
        let file_jobs: Vec<&Vec<OsString>> = jobs
            .iter()
            .filter_map(|j| match j {
                Job::Files { names, .. } => Some(names),
                Job::Folder { .. } => None,
            })
            .collect();
        assert!(file_jobs.len() > 1);
        assert_eq!(file_jobs.iter().map(|n| n.len()).sum::<usize>(), count);
        for names in file_jobs {
            assert!(names.iter().map(|n| n.len() + 3).sum::<usize>() <= MAX_FILE_NAMES_CHARS);
        }
    }

    #[test]
    fn exit_code_classification() {
        for ok in [0, 1, 3, 7] {
            assert!(!exit_code_is_failure(ok), "{ok}");
        }
        for bad in [8, 16, -1] {
            assert!(exit_code_is_failure(bad), "{bad}");
        }
    }
}
