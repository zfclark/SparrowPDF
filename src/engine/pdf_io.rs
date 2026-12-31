//! PDF open/save plumbing shared by every tool.
//!
//! All fallible operations map onto [`ToolError`] here so individual tools never
//! have to translate `lopdf`/`medpdf` errors themselves.

use std::fs;
use std::path::{Path, PathBuf};

use lopdf::dictionary;
use lopdf::Document;

use crate::model::{ConflictPolicy, ToolError};

/// Open a PDF, converting every library error into a [`ToolError`].
///
/// Encrypted documents are detected before decryption is attempted so the UI can
/// distinguish "needs a password" from "the password is wrong":
///
/// * no password supplied and the file is encrypted -> [`ToolError::PasswordRequired`]
/// * password supplied but rejected -> [`ToolError::WrongPassword`]
pub fn open_document(path: &Path, password: Option<&str>) -> Result<Document, ToolError> {
    if !path.exists() {
        return Err(ToolError::ReadFailed {
            path: path.to_path_buf(),
            detail: "文件不存在".to_string(),
        });
    }

    // First probe: does the file even parse? This also tells us whether it is
    // encrypted without needing a password.
    let probe = Document::load(path).map_err(|e| ToolError::ReadFailed {
        path: path.to_path_buf(),
        detail: e.to_string(),
    })?;

    if !probe.is_encrypted() {
        return Ok(probe);
    }

    let Some(password) = password else {
        return Err(ToolError::PasswordRequired {
            path: path.to_path_buf(),
        });
    };

    // Re-open with the password so lopdf decrypts object streams during the read.
    let mut doc =
        Document::load_with_password(path, password).map_err(|_| ToolError::WrongPassword {
            path: path.to_path_buf(),
        })?;

    // Belt and braces: if the trailer still references /Encrypt, the password was
    // accepted by the handler but the content was not fully decrypted.
    if doc.is_encrypted() {
        doc.decrypt(password)
            .map_err(|_| ToolError::WrongPassword {
                path: path.to_path_buf(),
            })?;
    }

    Ok(doc)
}

/// Whether the file declares `/Encrypt` on disk.
///
/// Answering this needs no password (`lopdf` reads the trailer but cannot
/// decrypt object streams), which is what lets the decrypt tool say "this file
/// is not encrypted" instead of demanding a password that cannot exist.
pub fn is_encrypted(path: &Path) -> Result<bool, ToolError> {
    let doc = Document::load(path).map_err(|e| ToolError::ReadFailed {
        path: path.to_path_buf(),
        detail: e.to_string(),
    })?;
    Ok(doc.is_encrypted())
}

/// Open a PDF that is expected to be a normal, unencrypted working document.
///
/// Encrypted inputs still open fine here as long as a password is provided, but
/// the caller gets [`ToolError::PasswordRequired`] when it is missing.
pub fn open_for_edit(path: &Path, password: Option<&str>) -> Result<Document, ToolError> {
    open_document(path, password)
}

/// Human-facing detail for a write error.
///
/// Permission problems are the common "cannot save the output" case when the
/// app runs without administrator rights (protected folders such as
/// `C:\Program Files`, another user's profile, or a file currently locked by
/// a PDF viewer), so call both out explicitly instead of surfacing a raw
/// OS message.
pub(crate) fn write_error_detail(err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::PermissionDenied => {
            "没有写入权限：目录可能受系统保护（如 Program Files），或文件正被其他程序（如 PDF 阅读器）占用。请关闭占用该文件的程序；若目录受保护，请在「输出」中点击「选择输出文件…」改存到「文档」或桌面。".to_string()
        }
        _ => err.to_string(),
    }
}

/// Probe whether `dir` accepts file creation, so the UI can fall back to a
/// writable folder instead of failing at save time. The probe file is removed
/// immediately; a `false` answer means the process could not write there.
pub fn dir_is_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(".sparrow_write_probe");
    match fs::File::create(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Save `doc` to `path` through a sibling temp file, so a failed write never
/// leaves a half-written artifact behind.
pub fn save_document(
    doc: &mut Document,
    path: &Path,
    policy: ConflictPolicy,
) -> Result<(), ToolError> {
    ensure_still_free(path, policy)?;
    create_parent(path)?;

    let tmp = temp_sibling(path);
    doc.save(&tmp).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        ToolError::WriteFailed {
            path: path.to_path_buf(),
            detail: write_error_detail(&e),
        }
    })?;

    // `doc.save` wrote to the temp path; move it into place.
    commit_temp(path, &tmp)
}

/// Serialise `doc` to memory.
///
/// The batch tool needs the exact artifact size *before* committing to disk
/// (the 20 MB scan guard re-renders instead of patching a written file), so it
/// serialises once, checks, and then writes the bytes.
pub fn document_bytes(doc: &mut Document) -> Result<Vec<u8>, ToolError> {
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).map_err(|e| ToolError::Internal {
        detail: format!("生成 PDF 失败：{e}"),
    })?;
    Ok(bytes)
}

/// Write already-serialised bytes through a sibling temp file.
///
/// Same contract as [`save_document`] — conflict re-check, temp file, rename —
/// for callers that produced the bytes themselves.
pub fn write_file_atomic(
    path: &Path,
    bytes: &[u8],
    policy: ConflictPolicy,
) -> Result<(), ToolError> {
    ensure_still_free(path, policy)?;
    create_parent(path)?;

    let tmp = temp_sibling(path);
    fs::write(&tmp, bytes).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        ToolError::WriteFailed {
            path: path.to_path_buf(),
            detail: write_error_detail(&e),
        }
    })?;

    commit_temp(path, &tmp)
}

/// Create `path`'s parent directory when it is missing.
fn create_parent(path: &Path) -> Result<(), ToolError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    fs::create_dir_all(parent).map_err(|e| ToolError::WriteFailed {
        path: parent.to_path_buf(),
        detail: write_error_detail(&e),
    })
}

/// Move the finished temp file onto `path`.
///
/// `rename` replaces an existing target by itself (Unix `rename(2)`, Windows
/// `MoveFileEx` with `MOVEFILE_REPLACE_EXISTING`), so "the target exists" is
/// never the reason it fails. The common failure is transient: a virus scanner
/// or the indexer still holds the temp file for a moment.
///
/// Deleting `path` and retrying — the old behaviour — turned exactly that case
/// into data loss: the user's previous file was gone and the new one still did
/// not arrive, which breaks the atomic-write contract in AGENTS 3.3.
fn commit_temp(path: &Path, tmp: &Path) -> Result<(), ToolError> {
    // Windows search indexers and virus scanners can briefly deny the rename
    // immediately after the temp file is closed. Only the two explicit lock /
    // sharing errors are retried; the old target is never deleted to make room
    // new one, and every other failure returns immediately.
    #[cfg(windows)]
    const RETRY_DELAYS: &[std::time::Duration] = &[
        std::time::Duration::from_millis(10),
        std::time::Duration::from_millis(20),
        std::time::Duration::from_millis(40),
        std::time::Duration::from_millis(80),
        std::time::Duration::from_millis(160),
        std::time::Duration::from_millis(250),
        std::time::Duration::from_millis(250),
        std::time::Duration::from_millis(250),
        std::time::Duration::from_millis(250),
        std::time::Duration::from_millis(250),
        std::time::Duration::from_millis(250),
        std::time::Duration::from_millis(250),
    ];
    #[cfg(windows)]
    let mut retries = 0;

    loop {
        match fs::rename(tmp, path) {
            Ok(()) => return Ok(()),
            #[cfg(windows)]
            Err(err)
                if (err.kind() == std::io::ErrorKind::PermissionDenied
                    || err.raw_os_error() == Some(32))
                    && retries < RETRY_DELAYS.len() =>
            {
                std::thread::sleep(RETRY_DELAYS[retries]);
                retries += 1;
            }
            Err(err) => {
                let _ = fs::remove_file(tmp);
                return Err(ToolError::WriteFailed {
                    path: path.to_path_buf(),
                    detail: write_error_detail(&err),
                });
            }
        }
    }
}

/// A temp path next to `path`, so the final rename stays on the same volume.
fn temp_sibling(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output.pdf".to_string());
    path.with_file_name(format!(".{name}.sparrowtmp"))
}

/// Number of pages, as the page tree reports it.
pub fn page_count(doc: &Document) -> u32 {
    doc.get_pages().len() as u32
}

/// Page count of a file on disk, without handing a `Document` to the caller.
///
/// This is the only page-count entry point the UI layer may use, so no `lopdf`
/// type crosses into `ui`.
pub fn page_count_of(path: &Path, password: Option<&str>) -> Result<u32, ToolError> {
    let doc = open_document(path, password)?;
    Ok(page_count(&doc))
}

/// Write a file to disk with a mapped error.
pub fn write_file(path: &Path, bytes: &[u8], policy: ConflictPolicy) -> Result<(), ToolError> {
    ensure_still_free(path, policy)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| ToolError::WriteFailed {
                path: parent.to_path_buf(),
                detail: write_error_detail(&e),
            })?;
        }
    }
    fs::write(path, bytes).map_err(|e| ToolError::WriteFailed {
        path: path.to_path_buf(),
        detail: write_error_detail(&e),
    })
}

/// Parse `1-3,7` style page specs into sorted, 1-based, de-duplicated pages.
///
/// Unlike `medpdf::parse_page_spec`, out-of-range pages are an error rather than
/// being silently dropped, because silently producing a 3-page file from a
/// 5-page request would break the output assertion.
pub fn parse_pages(spec: &str, total: u32) -> Result<Vec<u32>, ToolError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(ToolError::InvalidPageRange {
            detail: "页码范围为空".to_string(),
        });
    }
    if trimmed.eq_ignore_ascii_case("all") || trimmed == "全部" {
        return Ok((1..=total).collect());
    }

    let mut pages: Vec<u32> = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (start, end) = match part.split_once('-') {
            Some((a, b)) => {
                let start = parse_page_number(a, total)?;
                let end = if b.trim().is_empty() {
                    total
                } else {
                    parse_page_number(b, total)?
                };
                (start, end)
            }
            None => {
                let n = parse_page_number(part, total)?;
                (n, n)
            }
        };
        if start > end {
            return Err(ToolError::InvalidPageRange {
                detail: format!("起始页 {start} 大于结束页 {end}"),
            });
        }
        for n in start..=end {
            if !pages.contains(&n) {
                pages.push(n);
            }
        }
    }

    if pages.is_empty() {
        return Err(ToolError::InvalidPageRange {
            detail: format!("无法从「{spec}」解析出任何页码"),
        });
    }
    pages.sort_unstable();
    Ok(pages)
}

fn parse_page_number(raw: &str, total: u32) -> Result<u32, ToolError> {
    let n: u32 = raw
        .trim()
        .parse()
        .map_err(|_| ToolError::InvalidPageRange {
            detail: format!("「{}」不是合法页码", raw.trim()),
        })?;
    if n == 0 {
        return Err(ToolError::InvalidPageRange {
            detail: "页码从 1 开始".to_string(),
        });
    }
    if total > 0 && n > total {
        return Err(ToolError::InvalidPageRange {
            detail: format!("页码 {n} 超出总页数 {total}"),
        });
    }
    Ok(n)
}

/// Current `/Rotate` of a page, normalized to 0/90/180/270.
pub fn page_rotation(doc: &Document, page_id: lopdf::ObjectId) -> u32 {
    medpdf::get_page_rotation(doc, page_id)
}

/// Size of a page as the reader sees it, `/Rotate` applied.
///
/// A page stored as 595 x 842 with `/Rotate 90` is displayed 842 x 595, so
/// every "which way is this page" decision must go through here rather than
/// through the raw MediaBox.
pub fn displayed_page_size(doc: &Document, page_id: lopdf::ObjectId) -> (f32, f32) {
    let [x0, y0, x1, y1] = page_media_box(doc, page_id);
    let (w, h) = ((x1 - x0).abs(), (y1 - y0).abs());
    match page_rotation(doc, page_id) {
        90 | 270 => (h, w),
        _ => (w, h),
    }
}

/// Copy inheritable page attributes from the page-tree ancestors onto the page
/// dictionary itself.
///
/// PDF lets `/Resources`, `/MediaBox`, `/CropBox` and `/Rotate` live on an
/// ancestor `/Pages` node. `copy_page_with_cache` (and every other page-copy
/// helper in `medpdf`) copies the page dictionary verbatim, so such a page
/// arrives in the target document without its resources (fonts and images gone,
/// the page renders blank) and without its size. Calling this before a copy
/// materialises the inherited values as ordinary entries; only keys the page
/// does not already own are filled in, so nothing is overridden.
///
/// The caller passes its *in-memory* document: the copy is never saved back, so
/// the user's file keeps its compact page tree.
pub fn inherit_page_attributes(
    doc: &mut Document,
    page_id: lopdf::ObjectId,
) -> Result<(), ToolError> {
    const KEYS: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];

    let page = doc
        .get_object(page_id)
        .and_then(|o| o.as_dict())
        .map_err(|e| ToolError::Internal {
            detail: format!("页面对象损坏：{e}"),
        })?;
    let missing: Vec<&[u8]> = KEYS.iter().copied().filter(|k| page.get(k).is_err()).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut parent = page
        .get(b"Parent")
        .ok()
        .and_then(|o| o.as_reference().ok());

    // Walk up until every missing key is found or the tree ends.
    let mut found: Vec<(&[u8], lopdf::Object)> = Vec::with_capacity(missing.len());
    let mut depth = 0;
    while let Some(id) = parent {
        depth += 1;
        // A cyclic /Parent chain would otherwise loop forever.
        if depth > 64 {
            break;
        }
        let Some(dict) = doc.get_object(id).ok().and_then(|o| o.as_dict().ok()) else {
            break;
        };
        for key in &missing {
            if found.iter().any(|(known, _)| known == key) {
                continue;
            }
            if let Ok(value) = dict.get(key) {
                found.push((*key, value.clone()));
            }
        }
        if found.len() == missing.len() {
            break;
        }
        parent = dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok());
    }

    let page = doc
        .get_object_mut(page_id)
        .and_then(|o| o.as_dict_mut())
        .map_err(|e| ToolError::Internal {
            detail: format!("页面对象损坏：{e}"),
        })?;
    for (key, value) in found {
        page.set(key.to_vec(), value);
    }
    Ok(())
}

/// Media box of a page as `[x0, y0, x1, y1]`, defaulting to A4.
pub fn page_media_box(doc: &Document, page_id: lopdf::ObjectId) -> [f32; 4] {
    medpdf::get_page_media_box(doc, page_id).unwrap_or([0.0, 0.0, 595.0, 842.0])
}

/// Decide the final path of every planned output before anything is written.
///
/// `Report` returns every clashing path at once (not just the first) so the UI
/// can say "3 个文件已存在" and offer a single decision for the whole run.
/// `Unique` keeps the previous files and picks `name-2`, `name-3`, …; names
/// reserved by the same run are skipped too, so two planned files can never be
/// renamed onto each other.
pub fn resolve_outputs(
    planned: &[std::path::PathBuf],
    policy: ConflictPolicy,
) -> Result<Vec<std::path::PathBuf>, ToolError> {
    match policy {
        ConflictPolicy::Report => {
            let existing: Vec<_> = planned.iter().filter(|p| p.exists()).cloned().collect();
            if existing.is_empty() {
                Ok(planned.to_vec())
            } else {
                Err(ToolError::OutputExists { paths: existing })
            }
        }
        ConflictPolicy::Overwrite => Ok(planned.to_vec()),
        ConflictPolicy::Unique => {
            let mut taken: std::collections::BTreeSet<std::path::PathBuf> =
                planned.iter().cloned().collect();
            let mut resolved = Vec::with_capacity(planned.len());
            for path in planned {
                resolved.push(unique_path(path, &mut taken)?);
            }
            Ok(resolved)
        }
    }
}

/// [`resolve_outputs`] for a tool that writes exactly one file.
pub fn resolve_output(path: &Path, policy: ConflictPolicy) -> Result<PathBuf, ToolError> {
    let mut resolved = resolve_outputs(std::slice::from_ref(&path.to_path_buf()), policy)?;
    Ok(resolved.remove(0))
}

/// Refuse an output path that is one of this run's inputs.
///
/// Tools name their result `<原名>_replaced.pdf` / `_compressed.pdf` next to
/// the source, and the panel lets the user pick any path — including the input
/// itself. With `Overwrite` (or a session-wide overwrite policy) that would
/// replace the original bytes with the derived file, silently destroying the
/// only copy of the source. Called after [`resolve_output`] so a `Unique`
/// rename is already accounted for.
pub fn ensure_output_is_not_input(out: &Path, inputs: &[&Path]) -> Result<(), ToolError> {
    let clash = inputs.iter().find(|input| same_file(out, input));
    if let Some(input) = clash {
        return Err(ToolError::WriteFailed {
            path: out.to_path_buf(),
            detail: format!(
                "输出路径与输入文件相同（{}），继续会覆盖原件；请另选输出位置或文件名",
                input.display()
            ),
        });
    }
    Ok(())
}

/// Whether two paths name the same file.
///
/// The output usually does not exist yet, so both sides fall back to
/// "canonical parent + file name"; Windows and macOS fold the name's case,
/// because that is how their filesystems compare it.
fn same_file(a: &Path, b: &Path) -> bool {
    if let (Ok(x), Ok(y)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return x == y;
    }
    let key = |path: &Path| -> Option<String> {
        let parent = fs::canonicalize(path.parent().unwrap_or_else(|| Path::new("."))).ok()?;
        let name = path.file_name()?.to_string_lossy().into_owned();
        let joined = parent.join(name).to_string_lossy().into_owned();
        Some(if cfg!(any(windows, target_os = "macos")) {
            joined.to_lowercase()
        } else {
            joined
        })
    };
    match (key(a), key(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// First free `<stem>-N.<ext>` next to `path`.
///
/// Running out of serials is an error, not a fallback: returning the original
/// path would overwrite the very file the caller asked to preserve.
fn unique_path(
    path: &Path,
    taken: &mut std::collections::BTreeSet<PathBuf>,
) -> Result<PathBuf, ToolError> {
    if !path.exists() {
        return Ok(path.to_path_buf());
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_string());
    for serial in 2..10_000u32 {
        let name = if ext.is_empty() {
            format!("{stem}-{serial}")
        } else {
            format!("{stem}-{serial}.{ext}")
        };
        let candidate = parent.join(name);
        if !candidate.exists() && !taken.contains(&candidate) {
            taken.insert(candidate.clone());
            return Ok(candidate);
        }
    }
    Err(ToolError::OutputNameExhausted {
        path: path.to_path_buf(),
    })
}

/// Refuse a path that already exists unless the caller asked to overwrite.
///
/// `resolve_outputs` runs before a tool starts rendering, which can take
/// minutes; the file could appear in the meantime (another instance, another
/// program). Re-checking right before the rename closes that window to the
/// microseconds between the check and the move.
fn ensure_still_free(path: &Path, policy: ConflictPolicy) -> Result<(), ToolError> {
    if policy == ConflictPolicy::Report && path.exists() {
        return Err(ToolError::OutputExists {
            paths: vec![path.to_path_buf()],
        });
    }
    Ok(())
}

/// Delete a file if it exists, ignoring errors (used when verification fails).
pub fn remove_quietly(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Create an empty document with a valid catalog and a single `/Pages` node.
pub fn new_document() -> Document {
    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    doc.objects.insert(
        pages_id,
        lopdf::Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => Vec::<lopdf::Object>::new(),
            "Count" => 0i64,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    doc
}

/// Copy the listed 1-based pages of `source` into `dest`, preserving order.
///
/// `medpdf::copy_page_with_cache` deep-copies every referenced object, shares
/// resources across calls, re-parents each new page onto `dest`'s `/Pages` node
/// and appends it to `/Kids`, so the insertion order is the output order.
pub fn copy_pages(dest: &mut Document, source: &Document, pages: &[u32]) -> Result<(), ToolError> {
    let mut cache: std::collections::BTreeMap<lopdf::ObjectId, lopdf::ObjectId> =
        std::collections::BTreeMap::new();
    for page in pages {
        copy_page(dest, source, *page, &mut cache)?;
    }
    Ok(())
}

/// Copy one page, reusing a caller-held object cache.
///
/// Callers that interleave copies from several documents (page replacement
/// copies kept pages from one file and imported pages from another) keep one
/// cache per source so shared fonts and images are still deduplicated.
pub fn copy_page(
    dest: &mut Document,
    source: &Document,
    page: u32,
    cache: &mut std::collections::BTreeMap<lopdf::ObjectId, lopdf::ObjectId>,
) -> Result<lopdf::ObjectId, ToolError> {
    medpdf::copy_page_with_cache(dest, source, page, cache).map_err(|e| {
        ToolError::Internal {
            detail: format!("复制第 {page} 页失败：{e}"),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        // `CARGO_TARGET_TMPDIR` is a compile-time value and is not defined for
        // lib unit tests, so fall back to the workspace's own `target/tmp`.
        let base = match option_env!("CARGO_TARGET_TMPDIR") {
            Some(base) => PathBuf::from(base),
            None => {
                let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("target")
                    .join("tmp");
                let _ = fs::create_dir_all(&base);
                base
            }
        };
        let dir = base.join(format!("sparrowpdf-pdfio-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    /// A failed rename must leave the existing output untouched.
    ///
    /// The removed fallback deleted the target first, so any transient rename
    /// failure (a scanner holding the temp file) destroyed the user's file.
    #[test]
    fn failed_commit_keeps_the_existing_output() {
        let dir = scratch("commit-fail");
        let target = dir.join("report.pdf");
        fs::write(&target, b"previous artifact").unwrap();

        // Never created: the rename cannot succeed.
        let missing_tmp = temp_sibling(&target);
        let err = commit_temp(&target, &missing_tmp).expect_err("rename must fail");
        assert!(matches!(err, ToolError::WriteFailed { .. }), "{err:?}");
        assert_eq!(
            fs::read(&target).unwrap(),
            b"previous artifact",
            "the file the user already had must survive"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The happy path still replaces the target and leaves no temp file.
    #[test]
    fn atomic_write_replaces_the_target_and_cleans_the_temp_file() {
        let dir = scratch("commit-ok");
        let target = dir.join("out.bin");
        fs::write(&target, b"old").unwrap();

        write_file_atomic(&target, b"new", ConflictPolicy::Overwrite).expect("overwrite");
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no .sparrowtmp may be left behind"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A short-lived Windows file lock is resolved by the bounded retry, not
    /// by deleting the old artifact or weakening the final error path.
    #[cfg(windows)]
    #[test]
    fn atomic_write_retries_short_lived_target_lock() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = scratch("commit-transient-lock");
        let target = dir.join("out.pdf");
        fs::write(&target, b"old").unwrap();
        let blocker = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&target)
            .expect("lock the old target");
        let started = std::time::Instant::now();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            drop(blocker);
        });

        write_file_atomic(&target, b"new", ConflictPolicy::Overwrite)
            .expect("rename succeeds after the lock is released");
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(50),
            "the test must prove the lock delayed the first commit"
        );
        releaser.join().expect("release thread");
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(!temp_sibling(&target).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Dropping the fallback must not weaken the conflict re-check.
    #[test]
    fn atomic_write_refuses_an_existing_target_under_report() {
        let dir = scratch("commit-report");
        let target = dir.join("out.bin");
        fs::write(&target, b"old").unwrap();

        let err = write_file_atomic(&target, b"new", ConflictPolicy::Report)
            .expect_err("Report must refuse an existing file");
        assert!(matches!(err, ToolError::OutputExists { .. }), "{err:?}");
        assert_eq!(fs::read(&target).unwrap(), b"old");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A page that inherits its size and resources from the `/Pages` node must
    /// carry them itself once materialised: copying the page dictionary alone
    /// (what every page-copy helper does) would otherwise produce a page with
    /// no size and no fonts.
    #[test]
    fn inherited_page_attributes_are_materialised_on_the_page() {
        use lopdf::{dictionary, Document, Object};

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let content_id = doc.add_object(lopdf::Stream::new(
            lopdf::Dictionary::new(),
            b"BT /F1 12 Tf 72 720 Td (x) Tj ET".to_vec(),
        ));
        // Nothing but /Parent on the page itself.
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Count" => 1i64,
                "Kids" => vec![page_id.into()],
                "MediaBox" => vec![0.into(), 0.into(), 300.into(), 400.into()],
                "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
            }),
        );

        inherit_page_attributes(&mut doc, page_id).expect("materialise");
        let page = doc.get_object(page_id).unwrap().as_dict().unwrap();
        assert!(page.get(b"MediaBox").is_ok(), "size is copied down");
        assert!(page.get(b"Resources").is_ok(), "resources are copied down");
        // The page's own /Contents must survive untouched.
        assert!(page.get(b"Contents").is_ok());

        // Idempotent: a second pass must not disturb the page.
        inherit_page_attributes(&mut doc, page_id).expect("second pass");
        assert!(
            doc.get_object(page_id)
                .unwrap()
                .as_dict()
                .unwrap()
                .get(b"Count")
                .is_err(),
            "only page keys are touched"
        );
    }
}
