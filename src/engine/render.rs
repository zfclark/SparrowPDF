//! Pure-Rust PDF page rasterizer.
//!
//! Interprets a page's content stream (via `lopdf`) and paints it with the
//! in-crate software rasterizer in [`super::raster`]. No PDFium, no MuPDF, no
//! C/C++ libraries and no new dependencies are involved.
//!
//! The fidelity boundary is intentional and documented in README: text (simple,
//! CID and Type3 fonts, embedded TrueType programs or the system substitute),
//! vector paths, solid colours, images with DCTDecode/FlateDecode and their
//! soft masks, indexed colour and the standard page transformations are
//! supported; shadings, blend modes, clipping paths, transparency groups and
//! CFF outlines are approximated or skipped.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;

use lopdf::{Document, Object, ObjectId};

use super::raster::{self, ImageRgba, Matrix, Path, Pixmap};
use super::ttf::TrueTypeFont;

/// Rough flavour of a font, used to substitute the closest system face.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Sans,
    Serif,
    Mono,
}

struct LoadedFont {
    family: Family,
    font: TrueTypeFont,
}

/// Resolves fonts for text rendering.
///
/// One face per family (sans / serif / mono) is loaded, not just the first
/// match: a document set in Times or Courier kept being drawn with the CJK sans
/// face, and any character that face lacked disappeared. Several faces also give
/// [`Self::resolve`] somewhere to fall back to per glyph.
pub struct FontSet {
    fonts: Vec<LoadedFont>,
}

/// Upper bound on the font bytes kept in memory; a 40 MB CJK collection on
/// macOS would otherwise be followed by two more faces nobody asked for.
const MAX_FONT_BYTES: usize = 56 * 1024 * 1024;

impl FontSet {
    pub fn system() -> Self {
        const SANS: &[&str] = &[
            r"C:/Windows/Fonts/msyh.ttc",
            r"C:/Windows/Fonts/msyh.ttf",
            "/System/Library/Fonts/PingFang.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            r"C:/Windows/Fonts/segoeui.ttf",
            r"C:/Windows/Fonts/arial.ttf",
        ];
        const SERIF: &[&str] = &[
            r"C:/Windows/Fonts/simsun.ttc",
            r"C:/Windows/Fonts/times.ttf",
            "/System/Library/Fonts/Songti.ttc",
            "/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf",
            r"C:/Windows/Fonts/georgia.ttf",
        ];
        const MONO: &[&str] = &[
            r"C:/Windows/Fonts/consola.ttf",
            r"C:/Windows/Fonts/cour.ttf",
            "/System/Library/Fonts/Menlo.ttc",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        ];

        let mut fonts: Vec<LoadedFont> = Vec::new();
        let mut loaded_paths: Vec<String> = Vec::new();
        let mut total_bytes = 0usize;
        for (family, candidates) in [
            (Family::Sans, SANS),
            (Family::Serif, SERIF),
            (Family::Mono, MONO),
        ] {
            for path in candidates {
                if loaded_paths.iter().any(|loaded| loaded == path) {
                    continue;
                }
                if total_bytes >= MAX_FONT_BYTES {
                    break;
                }
                let Ok(bytes) = std::fs::read(path) else {
                    continue;
                };
                total_bytes += bytes.len();
                // `.ttc` collections keep absolute table offsets — parse each
                // face from the full file via `parse_at` (slicing a face out
                // would misalign every table).
                let faces: Vec<(usize, Vec<u8>)> = if bytes.starts_with(b"ttcf") {
                    ttc_offsets(&bytes)
                        .into_iter()
                        .map(|off| (off, bytes.clone()))
                        .collect()
                } else {
                    vec![(0, bytes)]
                };
                let mut parsed = None;
                for (base, data) in faces {
                    if let Some(font) = TrueTypeFont::parse_at(data, base) {
                        parsed = Some(font);
                        break;
                    }
                }
                if let Some(font) = parsed {
                    loaded_paths.push((*path).to_string());
                    fonts.push(LoadedFont { family, font });
                    break;
                }
            }
        }
        Self { fonts }
    }

    pub fn is_empty(&self) -> bool {
        self.fonts.is_empty()
    }

    pub fn primary(&self) -> Option<&TrueTypeFont> {
        self.fonts.first().map(|loaded| &loaded.font)
    }

    /// Closest face for a PDF `/BaseFont` name.
    ///
    /// Name matching, not metrics: the point is to stop drawing a Times
    /// document with a CJK gothic face, which changes every glyph's width.
    pub fn pick(&self, base: &str) -> Option<&TrueTypeFont> {
        let lower = base.to_ascii_lowercase();
        let family = if ["times", "serif", "song", "宋", "ming", "georgia", "roman"]
            .iter()
            .any(|key| lower.contains(key))
        {
            Family::Serif
        } else if ["courier", "mono", "consol", "menlo"]
            .iter()
            .any(|key| lower.contains(key))
        {
            Family::Mono
        } else {
            Family::Sans
        };
        self.fonts
            .iter()
            .find(|loaded| loaded.family == family)
            .map(|loaded| &loaded.font)
            .or_else(|| self.primary())
    }

    /// Glyph for `ch`: the preferred face first, then any loaded face.
    ///
    /// The fallback is what keeps a mixed-script run from losing characters —
    /// the reason text used to vanish in the middle of a line.
    pub fn resolve<'a>(
        &'a self,
        preferred: Option<&'a TrueTypeFont>,
        ch: char,
    ) -> Option<(&'a TrueTypeFont, u16)> {
        if let Some(font) = preferred {
            let gid = font.glyph_for_char(ch);
            if gid != 0 {
                return Some((font, gid));
            }
        }
        self.fonts.iter().find_map(|loaded| {
            let gid = loaded.font.glyph_for_char(ch);
            (gid != 0).then_some((&loaded.font, gid))
        })
    }
}

fn ttc_offsets(bytes: &[u8]) -> Vec<usize> {
    if bytes.len() < 12 {
        return Vec::new();
    }
    let count = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    let mut out = Vec::new();
    for i in 0..count.min(4) {
        let at = 12 + i * 4;
        if at + 4 > bytes.len() {
            break;
        }
        out.push(
            u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize,
        );
    }
    out
}

/// Render the listed 1-based pages of `path` as small thumbnails.
///
/// Opens the document once and scales each page to roughly `height_px`
/// device pixels (handy for preview strips). Returns `(page, pixmap)` pairs
/// in the same order as `pages`.
pub fn render_page_thumbnails(
    path: &std::path::Path,
    password: Option<&str>,
    pages: &[u32],
    height_px: f32,
    fonts: &FontSet,
) -> Result<Vec<(u32, Pixmap)>, String> {
    let doc = crate::engine::pdf_io::open_document(path, password).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(pages.len());
    for &page in pages {
        let page_id = doc
            .get_pages()
            .get(&page)
            .copied()
            .ok_or_else(|| format!("页码 {page} 不存在"))?;
        let (_x0, _y0, _x1, y1) = media_box(&doc, page_id);
        let dpi = ((height_px / y1.abs().max(1.0)) * 72.0)
            .round()
            .clamp(2.0, 72.0) as u32;
        let pixmap = render_page(&doc, page_id, dpi, fonts)?;
        out.push((page, pixmap));
    }
    Ok(out)
}

/// Result of one background thumbnail batch.
pub type ThumbnailBatch = Result<Vec<(u32, Pixmap)>, String>;

struct ThumbnailRequest {
    path: PathBuf,
    password: Option<String>,
    pages: Vec<u32>,
    height_px: f32,
}

/// One persistent worker for all PDF thumbnail batches in a preview session.
///
/// Requests and results are poll-based: the UI never waits for the worker or
/// holds a lock while a page is rasterized. Font discovery and caching live on
/// the worker, so neither the first nor a later batch initializes fonts on the
/// UI thread.
pub struct ThumbnailWorker {
    requests: mpsc::Sender<ThumbnailRequest>,
    responses: mpsc::Receiver<ThumbnailBatch>,
}

impl ThumbnailWorker {
    /// Start the worker. `notify` runs after every completed batch so an event
    /// loop can wake immediately instead of waiting for its next polling tick.
    pub fn new<F>(notify: F) -> std::io::Result<Self>
    where
        F: Fn() + Send + Sync + 'static,
    {
        let (request_tx, request_rx) = mpsc::channel::<ThumbnailRequest>();
        let (response_tx, response_rx) = mpsc::channel::<ThumbnailBatch>();
        std::thread::Builder::new()
            .name("sparrow-pdf-preview".into())
            .spawn(move || {
                let mut fonts = None;
                while let Ok(request) = request_rx.recv() {
                    let fonts = fonts.get_or_insert_with(FontSet::system);
                    let result = render_page_thumbnails(
                        &request.path,
                        request.password.as_deref(),
                        &request.pages,
                        request.height_px,
                        fonts,
                    );
                    if response_tx.send(result).is_err() {
                        break;
                    }
                    notify();
                }
            })?;
        Ok(Self {
            requests: request_tx,
            responses: response_rx,
        })
    }

    /// Queue one batch. The preview shell permits only one outstanding request.
    pub fn start(
        &self,
        path: &std::path::Path,
        password: Option<String>,
        pages: &[u32],
        height_px: f32,
    ) -> Result<(), String> {
        self.requests
            .send(ThumbnailRequest {
                path: path.to_path_buf(),
                password,
                pages: pages.to_vec(),
                height_px,
            })
            .map_err(|_| "后台预览线程已退出".to_string())
    }

    pub fn try_recv(&self) -> Result<ThumbnailBatch, mpsc::TryRecvError> {
        self.responses.try_recv()
    }
}

/// Render one page to an RGBA pixmap at `dpi`.
pub fn render_page(
    doc: &Document,
    page_id: ObjectId,
    dpi: u32,
    fonts: &FontSet,
) -> Result<Pixmap, String> {
    let (x0, y0, x1, y1) = media_box(doc, page_id);
    let page_w = (x1 - x0).abs();
    let page_h = (y1 - y0).abs();
    if page_w < 1.0 || page_h < 1.0 {
        return Err("页面尺寸无效".to_string());
    }

    let rotation = page_rotation(doc, page_id);
    let (vis_w, vis_h) = if matches!(rotation, 90 | 270) {
        (page_h, page_w)
    } else {
        (page_w, page_h)
    };

    let scale = dpi as f32 / 72.0;
    let width = (vis_w * scale).round().max(1.0) as u32;
    let height = (vis_h * scale).round().max(1.0) as u32;

    let mut pixmap = Pixmap::new(width, height, [255, 255, 255]);
    let content = doc
        .get_page_content(page_id)
        .map_err(|e| format!("无法读取页面内容：{e}"))?;
    let ops = lopdf::content::Content::decode(&content)
        .map_err(|e| format!("无法解析页面内容流：{e}"))?;

    // Base transform: user space -> page units -> /Rotate -> device pixels
    // with the y axis flipped so device y grows downward.
    let rotate = match rotation {
        90 => Some(Matrix::new(0.0, -1.0, 1.0, 0.0, 0.0, page_w)),
        180 => Some(Matrix::new(-1.0, 0.0, 0.0, -1.0, page_w, page_h)),
        270 => Some(Matrix::new(0.0, 1.0, -1.0, 0.0, page_h, 0.0)),
        _ => None,
    };
    let mut base = Matrix::new(scale, 0.0, 0.0, -scale, 0.0, vis_h * scale);
    if let Some(rotate) = rotate {
        base = base.mul(&rotate);
    }
    base = base.mul(&Matrix::translate(-x0, -y0));

    let mut state = State::new(base);
    let mut stack: Vec<State> = Vec::new();
    let resources = page_resources(doc, page_id);

    execute(
        doc,
        &ops.operations,
        &mut pixmap,
        &mut state,
        &mut stack,
        &resources,
        fonts,
        0,
    );

    Ok(pixmap)
}

fn media_box(doc: &Document, page_id: ObjectId) -> (f32, f32, f32, f32) {
    let mut current = page_id;
    for _ in 0..16 {
        let Ok(dict) = doc.get_dictionary(current) else {
            break;
        };
        if let Ok(Object::Array(arr)) = dict.get(b"MediaBox") {
            if arr.len() >= 4 {
                let nums: Vec<f32> = arr.iter().filter_map(number).collect();
                if nums.len() >= 4 {
                    return (nums[0], nums[1], nums[2], nums[3]);
                }
            }
        }
        match dict.get(b"Parent").and_then(Object::as_reference) {
            Ok(parent) => current = parent,
            Err(_) => break,
        }
    }
    (0.0, 0.0, 612.0, 792.0)
}

fn page_rotation(doc: &Document, page_id: ObjectId) -> u32 {
    let mut current = page_id;
    for _ in 0..16 {
        let Ok(dict) = doc.get_dictionary(current) else {
            break;
        };
        if let Ok(value) = dict.get(b"Rotate").and_then(Object::as_i64) {
            return ((value % 360 + 360) % 360) as u32;
        }
        match dict.get(b"Parent").and_then(Object::as_reference) {
            Ok(parent) => current = parent,
            Err(_) => break,
        }
    }
    0
}

fn number(obj: &Object) -> Option<f32> {
    obj.as_float()
        .ok()
        .or_else(|| obj.as_i64().ok().map(|v| v as f32))
}

/// Graphics state for the interpreter.
#[derive(Clone)]
struct State {
    ctm: Matrix,
    fill: [f32; 4],
    stroke: [f32; 4],
    line_width: f32,
    path: Path,
    /// Set while running a `d1` Type3 glyph: the text fill colour wins, and
    /// colour operators in the procedure must not override it.
    uniform_fill: bool,
}

impl State {
    fn new(ctm: Matrix) -> Self {
        Self {
            ctm,
            fill: [0.0, 0.0, 0.0, 1.0],
            stroke: [0.0, 0.0, 0.0, 1.0],
            line_width: 1.0,
            path: Path::new(),
            uniform_fill: false,
        }
    }
}

/// Page-level resources, resolved once.
#[derive(Default)]
struct Resources {
    xobjects: BTreeMap<Vec<u8>, ObjectId>,
    extgstates: BTreeMap<Vec<u8>, ObjectId>,
    /// Font resources, keyed by the name used in `Tf`.
    fonts: BTreeMap<Vec<u8>, FontResource>,
}

/// Everything text drawing needs to know about one `/Font` resource.
///
/// The glyphs come from a system font (no font program is executed), but the
/// *characters* must come from the document: a subset or CID font stores codes,
/// not Latin-1 bytes. `/ToUnicode` is the authoritative mapping; without it a
/// simple font falls back to WinAnsi and a composite font gives up.
#[derive(Default)]
struct FontResource {
    /// `/BaseFont`, used to pick a substitute with the right flavour.
    base: String,
    /// Two-byte codes (Type0 / CID-keyed).
    is_cid: bool,
    /// code -> character, parsed from `/ToUnicode`.
    to_unicode: BTreeMap<u32, char>,
    /// Embedded TrueType program (`/FontFile2`), if the file carries one.
    ///
    /// Using it is what makes a subset font readable at all: its codes are
    /// arbitrary indices, and a system font has no idea what they mean.
    embedded: Option<Box<TrueTypeFont>>,
    /// `/CIDToGIDMap`; `None` is `/Identity` (CID == glyph id).
    cid_to_gid: Option<Vec<u16>>,
    /// `/Encoding /Differences`: code -> glyph name.
    differences: BTreeMap<u8, String>,
    /// Type3 fonts store each glyph as a content stream instead of an outline.
    type3: Option<Type3Font>,
}

/// A Type3 font: the glyphs are procedures, not outlines.
///
/// Icon fonts and print drivers that predate CID fonts use Type3; without it
/// the glyphs have no outline to draw and the whole run disappears.
struct Type3Font {
    /// `/FontMatrix`: glyph space -> text space.
    matrix: Matrix,
    /// `/CharProcs`, keyed by glyph name.
    procs: BTreeMap<Vec<u8>, ObjectId>,
    /// Encoding code -> glyph name (`/Encoding /Differences`).
    names: BTreeMap<u8, Vec<u8>>,
    /// The font's own `/Resources`; a glyph may paint an image declared only
    /// there, and looking it up on the page would miss it.
    resources: Option<Resources>,
    /// Parsed procedures, so a repeated glyph is decoded once per page.
    cache: RefCell<BTreeMap<u8, Option<Rc<Type3Glyph>>>>,
}

struct Type3Glyph {
    ops: Vec<lopdf::content::Operation>,
    /// `d0` / `d1` horizontal displacement, in glyph space.
    width: f32,
    /// `d1`: the glyph takes the text fill colour, and colour operators inside
    /// the procedure are ignored.
    uniform: bool,
}

/// Remove the `d0` / `d1` statement from a Type3 glyph procedure.
///
/// Returns the remaining content, the advance (`wx`), and whether the glyph is
/// colour-uniform (`d1`). A procedure without either operator keeps its content
/// and reports a zero advance.
fn split_type3_width(content: &[u8]) -> (Vec<u8>, f32, bool) {
    // Token boundaries over the original bytes. Comments are skipped so a
    // `%` line cannot be mistaken for operands, but every byte is preserved:
    // joining tokens with spaces would swallow the newline after a comment and
    // make the rest of the procedure part of it, so nothing would be painted.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut index = 0usize;
    while index < content.len() {
        let byte = content[index];
        if byte == b'%' {
            // Both CR and LF end a comment; stopping only at LF would swallow
            // a `d1` that follows a lone CR.
            while index < content.len()
                && content[index] != b'\n'
                && content[index] != b'\r'
            {
                index += 1;
            }
            continue;
        }
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        let start = index;
        while index < content.len()
            && !content[index].is_ascii_whitespace()
            && content[index] != b'%'
        {
            index += 1;
        }
        spans.push((start, index));
    }

    for (position, (start, end)) in spans.iter().enumerate() {
        let token = &content[*start..*end];
        let operands = match token {
            b"d0" => 2,
            b"d1" => 6,
            _ => continue,
        };
        if position < operands {
            continue;
        }
        let (width_start, width_end) = spans[position - operands];
        let width = std::str::from_utf8(&content[width_start..width_end])
            .ok()
            .and_then(|text| text.parse::<f32>().ok())
            .unwrap_or(0.0)
            .abs();
        let mut kept = Vec::with_capacity(content.len());
        kept.extend_from_slice(&content[..width_start]);
        kept.extend_from_slice(&content[*end..]);
        return (kept, width, token == b"d1");
    }
    (content.to_vec(), 0.0, false)
}

impl Type3Font {
    fn glyph(&self, doc: &Document, code: u8) -> Option<Rc<Type3Glyph>> {
        {
            let cache = self.cache.borrow();
            if let Some(hit) = cache.get(&code) {
                return hit.clone();
            }
        }
        let parsed = self.parse(doc, code);
        self.cache.borrow_mut().insert(code, parsed.clone());
        parsed
    }

    fn parse(&self, doc: &Document, code: u8) -> Option<Rc<Type3Glyph>> {
        let name = self.names.get(&code)?;
        let id = self.procs.get(name)?;
        let stream = doc.get_object(*id).ok()?.as_stream().ok()?;
        let content = decoded_stream_content(stream)?;
        // `d0` / `d1` cannot go through the content lexer: it splits `d1` into
        // the operator `d` plus the number 1, which shifts every following
        // operand by one. Their only payload we need is the advance, so the
        // statement is lifted out of the stream and read here.
        let (content, width, uniform) = split_type3_width(&content);
        let ops = lopdf::content::Content::decode(&content).ok()?.operations;
        Some(Rc::new(Type3Glyph {
            ops,
            width,
            uniform,
        }))
    }
}

impl FontResource {
    /// Character for one code unit (a CID, or a single byte).
    fn char_for(&self, code: u32) -> Option<char> {
        if let Some(ch) = self.to_unicode.get(&code) {
            return Some(*ch);
        }
        let byte = u8::try_from(code).ok()?;
        self.differences
            .get(&byte)
            .and_then(|name| glyph_name_char(name))
            .or_else(|| win_ansi(byte))
    }

    /// Glyph id inside the embedded program, when the file ships one.
    fn glyph(&self, code: u32, ch: Option<char>) -> Option<u16> {
        let font = self.embedded.as_deref()?;
        if self.is_cid {
            let gid = match &self.cid_to_gid {
                Some(map) => *map.get(code as usize)?,
                None => u16::try_from(code).ok()?,
            };
            return (gid != 0).then_some(gid);
        }
        let gid = font.glyph_for_char(ch?);
        (gid != 0).then_some(gid)
    }
}

fn page_resources(doc: &Document, page_id: ObjectId) -> Resources {
    doc.get_dictionary(page_id)
        .ok()
        .and_then(|d| d.get(b"Resources").ok())
        .and_then(|o| deref_dict(doc, o))
        .map(|res| resources_from(doc, res))
        .unwrap_or_default()
}

/// Resolve one `/Resources` dictionary.
///
/// Also used for form XObjects: a form may carry its own dictionary, and its
/// text must be decoded with *that* font table rather than the page's.
fn resources_from(doc: &Document, res: &lopdf::Dictionary) -> Resources {
    let mut xobjects = BTreeMap::new();
    let mut extgstates = BTreeMap::new();
    let mut fonts = BTreeMap::new();

    if let Some(xo) = res.get(b"XObject").ok().and_then(|o| deref_dict(doc, o)) {
        for (name, value) in xo.iter() {
            if let Ok(id) = value.as_reference() {
                xobjects.insert(name.clone(), id);
            }
        }
    }
    if let Some(gs) = res.get(b"ExtGState").ok().and_then(|o| deref_dict(doc, o)) {
        for (name, value) in gs.iter() {
            if let Ok(id) = value.as_reference() {
                extgstates.insert(name.clone(), id);
            }
        }
    }
    if let Some(font_dict) = res.get(b"Font").ok().and_then(|o| deref_dict(doc, o)) {
        for (name, value) in font_dict.iter() {
            // A font may be an inline dictionary as well as a reference;
            // treating only references as fonts made those runs fall back to
            // WinAnsi and lose every non-Latin character.
            fonts.insert(name.clone(), parse_font(doc, value));
        }
    }
    Resources {
        xobjects,
        extgstates,
        fonts,
    }
}

thread_local! {
    /// Font-resource nesting depth. A Type3 font whose `/Resources` names the
    /// same font would otherwise recurse until the thread stack dies.
    static FONT_DEPTH: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// Read the parts of a `/Font` dictionary that affect *which characters* the
/// byte string stands for.
fn parse_font(doc: &Document, object: &Object) -> FontResource {
    const MAX_FONT_DEPTH: u8 = 4;
    if FONT_DEPTH.with(|depth| depth.get()) >= MAX_FONT_DEPTH {
        return FontResource::default();
    }
    FONT_DEPTH.with(|depth| depth.set(depth.get() + 1));
    let resource = parse_font_inner(doc, object);
    FONT_DEPTH.with(|depth| depth.set(depth.get() - 1));
    resource
}

fn parse_font_inner(doc: &Document, object: &Object) -> FontResource {
    /// A font program bigger than this is not a subset; keeping it would cost
    /// more memory than substituting a system face.
    const MAX_EMBEDDED_FONT: usize = 32 * 1024 * 1024;

    let Some(dict) = deref_dict(doc, object) else {
        return FontResource::default();
    };
    let name_of = |d: &lopdf::Dictionary, key: &[u8]| -> String {
        d.get(key)
            .ok()
            .and_then(|o| o.as_name().ok())
            .map(|n| String::from_utf8_lossy(n).into_owned())
            .unwrap_or_default()
    };
    let is_cid = name_of(dict, b"Subtype") == "Type0";

    // A composite font keeps its descriptor and CID map on the descendant.
    let descendant = if is_cid {
        dict.get(b"DescendantFonts")
            .ok()
            .and_then(|o| match o {
                Object::Array(items) => items.first(),
                other => Some(other),
            })
            .and_then(|o| deref_dict(doc, o))
    } else {
        Some(dict)
    };

    let base = {
        let own = name_of(dict, b"BaseFont");
        if own.is_empty() {
            descendant
                .map(|d| name_of(d, b"BaseFont"))
                .unwrap_or_default()
        } else {
            own
        }
    };

    let to_unicode = dict
        .get(b"ToUnicode")
        .ok()
        .and_then(|o| o.as_reference().ok())
        .and_then(|id| doc.get_object(id).ok())
        .and_then(|o| o.as_stream().ok())
        .and_then(decoded_stream_content)
        .map(|cmap| parse_to_unicode(&cmap))
        .unwrap_or_default();

    let embedded = descendant
        .and_then(|d| d.get(b"FontDescriptor").ok())
        .and_then(|o| deref_dict(doc, o))
        .and_then(|descriptor| embedded_program(doc, descriptor, MAX_EMBEDDED_FONT))
        .map(Box::new);

    let cid_to_gid = if is_cid {
        descendant
            .and_then(|d| d.get(b"CIDToGIDMap").ok())
            .and_then(|o| match o {
                // `/Identity` is also the default when the key is absent.
                Object::Name(name) if name == b"Identity" => None,
                Object::Reference(id) => doc
                    .get_object(*id)
                    .ok()
                    .and_then(|o| o.as_stream().ok())
                    .and_then(decoded_stream_content)
                    .map(|bytes| {
                        bytes
                            .chunks_exact(2)
                            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                            .collect()
                    }),
                _ => None,
            })
    } else {
        None
    };

    let differences = if is_cid {
        BTreeMap::new()
    } else {
        dict.get(b"Encoding")
            .ok()
            .and_then(|o| deref_dict(doc, o))
            .and_then(|enc| enc.get(b"Differences").ok())
            .and_then(|o| o.as_array().ok())
            .map(|items| parse_differences(items))
            .unwrap_or_default()
    };

    let is_type3 = name_of(dict, b"Subtype") == "Type3";
    let type3 = is_type3.then(|| parse_type3(dict, doc, &differences));

    FontResource {
        base,
        is_cid,
        to_unicode,
        embedded,
        cid_to_gid,
        differences,
        type3,
    }
}

/// Embedded font program, whichever key the producer used.
///
/// `/FontFile2` is TrueType, `/FontFile3` is CFF or OpenType and `/FontFile` is
/// Type1. Only the TrueType flavour can be outlined here, so a CFF program is
/// tried and rejected rather than ignored: OpenType with a `glyf` table lives
/// in `/FontFile3` often enough to matter.
fn embedded_program(
    doc: &Document,
    descriptor: &lopdf::Dictionary,
    max_bytes: usize,
) -> Option<TrueTypeFont> {
    for key in [b"FontFile2".as_slice(), b"FontFile3", b"FontFile"] {
        let Some(id) = descriptor.get(key).ok().and_then(|o| o.as_reference().ok()) else {
            continue;
        };
        let Some(stream) = doc.get_object(id).ok().and_then(|o| o.as_stream().ok()) else {
            continue;
        };
        let Some(program) = decoded_stream_content(stream) else {
            continue;
        };
        if program.len() > max_bytes {
            continue;
        }
        if let Some(font) = TrueTypeFont::parse(program) {
            return Some(font);
        }
    }
    None
}

/// Type3 font resources: `/FontMatrix`, `/CharProcs` and the encoding that maps
/// codes to procedure names.
fn parse_type3(dict: &lopdf::Dictionary, doc: &Document, differences: &BTreeMap<u8, String>) -> Type3Font {
    let matrix = dict
        .get(b"FontMatrix")
        .ok()
        .and_then(|o| o.as_array().ok())
        .map(|items| {
            let n: Vec<f32> = items.iter().filter_map(number).collect();
            if n.len() >= 6 {
                Matrix::new(n[0], n[1], n[2], n[3], n[4], n[5])
            } else {
                // The 1000-unit default is what almost every Type3 font uses.
                Matrix::scale(0.001, 0.001)
            }
        })
        .unwrap_or_else(|| Matrix::scale(0.001, 0.001));

    let procs = dict
        .get(b"CharProcs")
        .ok()
        .and_then(|o| deref_dict(doc, o))
        .map(|procs| {
            procs
                .iter()
                .filter_map(|(name, value)| value.as_reference().ok().map(|id| (name.clone(), id)))
                .collect()
        })
        .unwrap_or_default();

    let names = differences
        .iter()
        .map(|(code, name)| (*code, name.as_bytes().to_vec()))
        .collect();

    Type3Font {
        matrix,
        procs,
        names,
        resources: dict
            .get(b"Resources")
            .ok()
            .and_then(|o| deref_dict(doc, o))
            .map(|resources| resources_from(doc, resources)),
        cache: RefCell::new(BTreeMap::new()),
    }
}

/// `/Encoding /Differences`: a code number followed by one name per code.
fn parse_differences(items: &[Object]) -> BTreeMap<u8, String> {
    let mut map = BTreeMap::new();
    let mut code = 0u16;
    for item in items {
        match item {
            Object::Integer(_) | Object::Real(_) => {
                if let Some(value) = number(item) {
                    code = value.max(0.0) as u16;
                }
            }
            Object::Name(name) => {
                if let Ok(byte) = u8::try_from(code) {
                    map.insert(byte, String::from_utf8_lossy(name).into_owned());
                }
                code = code.wrapping_add(1);
            }
            _ => {}
        }
    }
    map
}

/// Character named by a `/Differences` glyph name.
///
/// Only the forms that actually appear in text-bearing documents are handled:
/// `uniXXXX`, `uXXXX`, PostScript single-character names, and the common
/// punctuation names. An unknown name falls through to the WinAnsi byte.
fn glyph_name_char(name: &str) -> Option<char> {
    if let Some(hex) = name.strip_prefix("uni") {
        return hex
            .get(..4)
            .and_then(|digits| u32::from_str_radix(digits, 16).ok())
            .and_then(char::from_u32);
    }
    if let Some(hex) = name.strip_prefix('u') {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    let mut chars = name.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return Some(ch);
    }
    Some(match name {
        "space" => ' ',
        "exclam" => '!',
        "quotedbl" => '"',
        "numbersign" => '#',
        "dollar" => '$',
        "percent" => '%',
        "ampersand" => '&',
        "quotesingle" => '\'',
        "parenleft" => '(',
        "parenright" => ')',
        "asterisk" => '*',
        "plus" => '+',
        "comma" => ',',
        "hyphen" | "minus" => '-',
        "period" => '.',
        "slash" => '/',
        "colon" => ':',
        "semicolon" => ';',
        "less" => '<',
        "equal" => '=',
        "greater" => '>',
        "question" => '?',
        "at" => '@',
        "bracketleft" => '[',
        "backslash" => '\\',
        "bracketright" => ']',
        "asciicircum" => '^',
        "underscore" => '_',
        "grave" => '`',
        "braceleft" => '{',
        "bar" => '|',
        "braceright" => '}',
        "asciitilde" => '~',
        "endash" => '\u{2013}',
        "emdash" => '\u{2014}',
        "quoteleft" => '\u{2018}',
        "quoteright" => '\u{2019}',
        "quotedblleft" => '\u{201C}',
        "quotedblright" => '\u{201D}',
        "bullet" => '\u{2022}',
        "ellipsis" => '\u{2026}',
        _ => return None,
    })
}

/// Parse the `bfchar` / `bfrange` sections of a ToUnicode CMap.
///
/// Only the two forms a text-bearing document actually uses are handled; the
/// rest of a CMap (codespace ranges, notdef ranges) does not change how a code
/// maps to a character.
fn parse_to_unicode(cmap: &[u8]) -> BTreeMap<u32, char> {
    #[derive(Clone)]
    enum Tok {
        Hex(Vec<u8>),
        Word(String),
    }

    // Hex strings and words must stay distinguishable: the count in front of
    // `beginbfchar` / `beginbfrange` is a word, and treating it as the first
    // source code shifted every pair by one token. That mis-mapping is why a
    // glyph could resolve to the wrong character (or to nothing) even though
    // the CMap was complete.
    fn tokenize(cmap: &[u8]) -> Vec<Tok> {
        let mut out = Vec::new();
        let mut index = 0usize;
        while index < cmap.len() {
            match cmap[index] {
                b'<' if cmap.get(index + 1) == Some(&b'<') => {
                    out.push(Tok::Word("<<".into()));
                    index += 2;
                }
                b'>' if cmap.get(index + 1) == Some(&b'>') => {
                    out.push(Tok::Word(">>".into()));
                    index += 2;
                }
                b'<' => {
                    let start = index + 1;
                    let mut end = start;
                    while end < cmap.len() && cmap[end] != b'>' {
                        end += 1;
                    }
                    out.push(Tok::Hex(cmap[start..end].to_vec()));
                    index = end + 1;
                }
                b'[' | b']' => {
                    out.push(Tok::Word((cmap[index] as char).to_string()));
                    index += 1;
                }
                b'%' => {
                    while index < cmap.len() && cmap[index] != b'\n' {
                        index += 1;
                    }
                }
                byte if byte.is_ascii_whitespace() => index += 1,
                _ => {
                    let start = index;
                    while index < cmap.len()
                        && !cmap[index].is_ascii_whitespace()
                        && !matches!(cmap[index], b'<' | b'>' | b'[' | b']' | b'%')
                    {
                        index += 1;
                    }
                    // A stray `>` or `]` would leave `index` untouched and spin
                    // forever; consume it and keep going.
                    if index == start {
                        index += 1;
                    } else {
                        out.push(Tok::Word(
                            String::from_utf8_lossy(&cmap[start..index]).into_owned(),
                        ));
                    }
                }
            }
        }
        out
    }

    let hex = |token: &[u8]| hex_value(token).unwrap_or(0);
    // The tokenizer keeps the ASCII digits of a hex string; destinations are
    // UTF-16BE bytes, so they have to be decoded before pairing them up. Using
    // the digits directly turned `<0030>` into U+3030 instead of '0', which is
    // why fallback glyphs came out as random CJK punctuation.
    let char_of = |token: &[u8]| -> Option<char> {
        let bytes = unhex(token);
        let units: Vec<u16> = bytes
            .chunks(2)
            .map(|pair| u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]))
            .collect();
        String::from_utf16_lossy(&units).chars().next()
    };
    fn as_hex(token: &Tok) -> Option<&[u8]> {
        match token {
            Tok::Hex(bytes) => Some(bytes),
            Tok::Word(_) => None,
        }
    }
    fn word(token: &Tok) -> Option<&str> {
        match token {
            Tok::Word(text) => Some(text.as_str()),
            Tok::Hex(_) => None,
        }
    }

    let tokens = tokenize(cmap);
    let mut map = BTreeMap::new();
    // Counts expanded codes, not surviving keys: several ranges may cover the
    // same codes and leave `map.len()` unchanged while doing all the work.
    let mut expanded = 0usize;
    let mut index = 0usize;
    while index < tokens.len() {
        match word(&tokens[index]) {
            Some("beginbfchar") => {
                index += 1;
                while index < tokens.len() {
                    if word(&tokens[index]) == Some("endbfchar") {
                        index += 1;
                        break;
                    }
                    match (
                        as_hex(&tokens[index]).map(hex),
                        tokens.get(index + 1).and_then(as_hex),
                    ) {
                        (Some(code), Some(dest)) => {
                            if let Some(ch) = char_of(dest) {
                                map.insert(code, ch);
                            }
                            index += 2;
                        }
                        // The section count, or anything else that is not a
                        // `<src> <dst>` pair.
                        _ => index += 1,
                    }
                }
            }
            Some("beginbfrange") => {
                index += 1;
                while index < tokens.len() {
                    if word(&tokens[index]) == Some("endbfrange") {
                        index += 1;
                        break;
                    }
                    let Some(low) = as_hex(&tokens[index]).map(hex) else {
                        index += 1;
                        continue;
                    };
                    let Some(high) = tokens.get(index + 1).and_then(as_hex).map(hex) else {
                        index += 1;
                        continue;
                    };
                    // Array form: `<lo> <hi> [ <dst> … ]`.
                    if tokens.get(index + 2).and_then(word) == Some("[") {
                        let mut cursor = index + 3;
                        let mut code = low;
                        while cursor < tokens.len() {
                            if word(&tokens[cursor]) == Some("]") {
                                cursor += 1;
                                break;
                            }
                            if let Some(dest) = as_hex(&tokens[cursor]) {
                                if let Some(ch) = char_of(dest) {
                                    map.insert(code, ch);
                                }
                                code += 1;
                            }
                            cursor += 1;
                        }
                        index = cursor;
                        continue;
                    }
                    let Some(dest) = tokens.get(index + 2).and_then(as_hex) else {
                        index += 1;
                        continue;
                    };
                    let Some(first) = char_of(dest) else {
                        index += 3;
                        continue;
                    };
                    let base = first as u32;
                    // A malformed range can declare millions of codes; walking
                    // it would hang the renderer. Legitimate CMaps stay far
                    // below this, and the per-CMap budget bounds the work even
                    // across many ranges.
                    const MAX_RANGE: u32 = 65_535;
                    const MAX_ENTRIES: usize = 200_000;
                    if high < low || high - low > MAX_RANGE {
                        index += 3;
                        continue;
                    }
                    let span = (high - low) as usize + 1;
                    if expanded + span > MAX_ENTRIES {
                        index += 3;
                        continue;
                    }
                    expanded += span;
                    for offset in 0..=high.saturating_sub(low) {
                        if let Some(ch) = char::from_u32(base + offset) {
                            map.insert(low + offset, ch);
                        }
                    }
                    index += 3;
                }
            }
            _ => index += 1,
        }
    }
    map
}

/// Decode a hex string (the bytes between `<` and `>`) into raw bytes.
fn unhex(token: &[u8]) -> Vec<u8> {
    let mut digits: Vec<u8> = Vec::with_capacity(token.len());
    for &byte in token {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => continue,
        };
        digits.push(digit);
    }
    // An odd digit count is padded with a leading zero, as the spec requires.
    if digits.len() % 2 == 1 {
        digits.insert(0, 0);
    }
    digits.chunks_exact(2).map(|pair| (pair[0] << 4) | pair[1]).collect()
}

fn hex_value(token: &[u8]) -> Option<u32> {
    let mut value = 0u32;
    let mut digits = 0;
    for &b in token {
        let digit = match b {
            b'0'..=b'9' => (b - b'0') as u32,
            b'a'..=b'f' => (b - b'a') as u32 + 10,
            b'A'..=b'F' => (b - b'A') as u32 + 10,
            _ => continue,
        };
        value = value * 16 + digit;
        digits += 1;
    }
    (digits > 0).then_some(value)
}

fn deref_dict<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a lopdf::Dictionary> {
    match obj {
        Object::Dictionary(d) => Some(d),
        // An ICC profile is a stream, and its `/N` lives on the stream
        // dictionary: `get_dictionary` only accepts real dictionaries, so an
        // ICCBased image used to be skipped as if it had no colour space.
        Object::Stream(stream) => Some(&stream.dict),
        Object::Reference(id) => doc.get_object(*id).ok().and_then(|o| deref_dict(doc, o)),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn execute(
    doc: &Document,
    ops: &[lopdf::content::Operation],
    pixmap: &mut Pixmap,
    state: &mut State,
    stack: &mut Vec<State>,
    resources: &Resources,
    fonts: &FontSet,
    depth: u8,
) {
    if depth > 8 {
        return;
    }

    let mut text = TextState::default();
    let mut text_stack: Vec<TextState> = Vec::new();

    for op in ops {
        let operands = &op.operands;
        match op.operator.as_str() {
            "q" => {
                stack.push(state.clone());
                text_stack.push(text.clone());
            }
            "Q" => {
                if let Some(previous) = stack.pop() {
                    *state = previous;
                }
                if let Some(previous) = text_stack.pop() {
                    text = previous;
                }
            }
            "cm" => {
                if let Some(m) = matrix_from(operands) {
                    state.ctm = state.ctm.mul(&m);
                }
            }
            "w" => {
                if let Some(v) = operands.first().and_then(number) {
                    state.line_width = v;
                }
            }
            // A `d1` Type3 glyph is painted in the text fill colour; the spec
            // forbids its procedure from overriding that.
            "g" => {
                if !state.uniform_fill {
                    if let Some(v) = operands.first().and_then(number) {
                        state.fill = [v, v, v, state.fill[3]];
                    }
                }
            }
            "G" => {
                if !state.uniform_fill {
                    if let Some(v) = operands.first().and_then(number) {
                        state.stroke = [v, v, v, state.stroke[3]];
                    }
                }
            }
            "rg" => {
                if !state.uniform_fill && operands.len() >= 3 {
                    let c: Vec<f32> = operands.iter().filter_map(number).collect();
                    if c.len() >= 3 {
                        state.fill = [c[0], c[1], c[2], state.fill[3]];
                    }
                }
            }
            "RG" => {
                if !state.uniform_fill && operands.len() >= 3 {
                    let c: Vec<f32> = operands.iter().filter_map(number).collect();
                    if c.len() >= 3 {
                        state.stroke = [c[0], c[1], c[2], state.stroke[3]];
                    }
                }
            }
            "k" => {
                if !state.uniform_fill && operands.len() >= 4 {
                    let c: Vec<f32> = operands.iter().filter_map(number).collect();
                    if c.len() >= 4 {
                        state.fill = cmyk_to_rgba(c[0], c[1], c[2], c[3], state.fill[3]);
                    }
                }
            }
            "K" => {
                if !state.uniform_fill && operands.len() >= 4 {
                    let c: Vec<f32> = operands.iter().filter_map(number).collect();
                    if c.len() >= 4 {
                        state.stroke = cmyk_to_rgba(c[0], c[1], c[2], c[3], state.stroke[3]);
                    }
                }
            }
            "m" => {
                if operands.len() >= 2 {
                    if let (Some(x), Some(y)) = (number(&operands[0]), number(&operands[1])) {
                        let p = state.ctm.apply((x, y));
                        state.path.move_to(p.0, p.1);
                    }
                }
            }
            "l" => {
                if operands.len() >= 2 {
                    if let (Some(x), Some(y)) = (number(&operands[0]), number(&operands[1])) {
                        let p = state.ctm.apply((x, y));
                        state.path.line_to(p.0, p.1);
                    }
                }
            }
            "c" => {
                if operands.len() >= 6 {
                    let n: Vec<f32> = operands.iter().filter_map(number).collect();
                    if n.len() >= 6 {
                        let c1 = state.ctm.apply((n[0], n[1]));
                        let c2 = state.ctm.apply((n[2], n[3]));
                        let end = state.ctm.apply((n[4], n[5]));
                        state.path.cubic_to(c1, c2, end);
                    }
                }
            }
            // `v` and `y` are short cubic forms. Treating both as a full `c`
            // (with the first operand reused as a control point) bent every
            // rounded icon corner the wrong way; `y` was also read one operand
            // short, so the curve ended at the wrong point.
            "v" => {
                if operands.len() >= 4 {
                    let n: Vec<f32> = operands.iter().filter_map(number).collect();
                    if n.len() >= 4 {
                        let start = state
                            .path
                            .contours
                            .last()
                            .and_then(|contour| contour.last().copied())
                            .unwrap_or_else(|| state.ctm.apply((n[0], n[1])));
                        let c2 = state.ctm.apply((n[0], n[1]));
                        let end = state.ctm.apply((n[2], n[3]));
                        state.path.cubic_to(start, c2, end);
                    }
                }
            }
            "y" => {
                // Four operands: the endpoint doubles as the second control
                // point. Reading six dropped conforming short curves.
                if operands.len() >= 4 {
                    let n: Vec<f32> = operands.iter().filter_map(number).collect();
                    if n.len() >= 4 {
                        let c1 = state.ctm.apply((n[0], n[1]));
                        let end = state.ctm.apply((n[2], n[3]));
                        state.path.cubic_to(c1, end, end);
                    }
                }
            }
            "h" => state.path.close(),
            "re" => {
                if operands.len() >= 4 {
                    let n: Vec<f32> = operands.iter().filter_map(number).collect();
                    if n.len() >= 4 {
                        let rect = Path {
                            contours: vec![vec![
                                state.ctm.apply((n[0], n[1])),
                                state.ctm.apply((n[0] + n[2], n[1])),
                                state.ctm.apply((n[0] + n[2], n[1] + n[3])),
                                state.ctm.apply((n[0], n[1] + n[3])),
                            ]],
                            closed: vec![true],
                        };
                        state.path.contours.extend(rect.contours);
                        state.path.closed.extend(rect.closed);
                    }
                }
            }
            "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" => {
                let even_odd = op.operator.ends_with('*');
                if even_odd {
                    raster::fill_even_odd(pixmap, &state.path, state.fill);
                } else {
                    raster::fill(pixmap, &state.path, state.fill);
                }
                if op.operator.starts_with('B') || op.operator.starts_with('b') {
                    let width = state.line_width * state.ctm.stroke_scale();
                    raster::stroke(pixmap, &state.path, state.stroke, width);
                }
                if op.operator.starts_with('b') {
                    state.path.close();
                }
                state.path = Path::new();
            }
            "S" | "s" => {
                if op.operator == "s" {
                    state.path.close();
                }
                let width = state.line_width * state.ctm.stroke_scale();
                raster::stroke(pixmap, &state.path, state.stroke, width.max(0.4));
                state.path = Path::new();
            }
            "n" => state.path = Path::new(),
            "gs" => {
                if let Some(Object::Name(name)) = operands.first() {
                    apply_extgstate(doc, pixmap, resources, name, state);
                }
            }
            "Do" => {
                if let Some(Object::Name(name)) = operands.first() {
                    draw_xobject(doc, pixmap, resources, name, state, fonts, depth);
                }
            }
            "BT" => {
                // BT resets the text matrix and line matrix only. Font, size,
                // spacing, leading and render mode belong to the graphics
                // state and survive BT/ET. Clearing them here dropped the font
                // for every `Tj` that follows the first block — which is how
                // most CJK producers emit text — and those runs then fell back
                // to WinAnsi at 12 pt: characters "disappeared" or turned into
                // Latin noise.
                text.line_matrix = Matrix::IDENTITY;
                text.matrix = Matrix::IDENTITY;
            }
            "ET" => {}
            "Tf" => {
                if operands.len() >= 2 {
                    if let Object::Name(name) = &operands[0] {
                        text.font = Some(name.clone());
                    }
                    if let Some(size) = number(&operands[1]) {
                        text.size = size;
                    }
                }
            }
            "Tm" => {
                if let Some(m) = matrix_from(operands) {
                    text.line_matrix = m;
                    text.matrix = m;
                }
            }
            "Td" => {
                if operands.len() >= 2 {
                    if let (Some(tx), Some(ty)) = (number(&operands[0]), number(&operands[1])) {
                        text.line_matrix = text.line_matrix.mul(&Matrix::translate(tx, ty));
                        text.matrix = text.line_matrix;
                    }
                }
            }
            "TD" => {
                if operands.len() >= 2 {
                    if let (Some(tx), Some(ty)) = (number(&operands[0]), number(&operands[1])) {
                        text.line_matrix = text.line_matrix.mul(&Matrix::translate(tx, ty));
                        text.matrix = text.line_matrix;
                        text.leading = -ty;
                    }
                }
            }
            "T*" => {
                text.line_matrix = text.line_matrix.mul(&Matrix::translate(0.0, -text.leading));
                text.matrix = text.line_matrix;
            }
            "TL" => {
                if let Some(v) = operands.first().and_then(number) {
                    text.leading = v;
                }
            }
            "Tc" => {
                if let Some(v) = operands.first().and_then(number) {
                    text.char_spacing = v;
                }
            }
            "Tw" => {
                if let Some(v) = operands.first().and_then(number) {
                    text.word_spacing = v;
                }
            }
            "Tz" => {
                if let Some(v) = operands.first().and_then(number) {
                    text.h_scale = v / 100.0;
                }
            }
            "Tr" => {
                if let Some(v) = operands.first().and_then(number) {
                    text.render_mode = v.clamp(0.0, 7.0) as u8;
                }
            }
            "Tj" => {
                if let Some(Object::String(bytes, _)) = operands.first() {
                    text.matrix = draw_text(doc, pixmap, state, &text, bytes, fonts, resources, text.matrix, depth);
                }
            }
            "'" => {
                text.line_matrix = text.line_matrix.mul(&Matrix::translate(0.0, -text.leading));
                text.matrix = text.line_matrix;
                if let Some(Object::String(bytes, _)) = operands.first() {
                    text.matrix = draw_text(doc, pixmap, state, &text, bytes, fonts, resources, text.matrix, depth);
                }
            }
            "\"" => {
                if operands.len() >= 3 {
                    if let (Some(aw), Some(ac)) = (number(&operands[0]), number(&operands[1])) {
                        text.word_spacing = aw;
                        text.char_spacing = ac;
                    }
                    text.line_matrix = text.line_matrix.mul(&Matrix::translate(0.0, -text.leading));
                    text.matrix = text.line_matrix;
                    if let Object::String(bytes, _) = &operands[2] {
                        text.matrix = draw_text(doc, pixmap, state, &text, bytes, fonts, resources, text.matrix, depth);
                    }
                }
            }
            "TJ" => {
                if let Some(Object::Array(items)) = operands.first() {
                    for item in items {
                        match item {
                            Object::String(bytes, _) => {
                                text.matrix = draw_text(
                                    doc,
                                    pixmap,
                                    state,
                                    &text,
                                    bytes,
                                    fonts,
                                    resources,
                                    text.matrix,
                                    depth,
                                );
                            }
                            other => {
                                if let Some(k) = number(other) {
                                    // Negative k in TJ moves text forward.
                                    let tx = -k / 1000.0 * text.size * text.h_scale;
                                    text.matrix =
                                        text.matrix.mul(&Matrix::translate(tx, 0.0));
                                }
                            }
                        }
                    }
                }
            }
            "BI" => {
                // Inline images are skipped: they are rare in generated PDFs and
                // parsing them requires the matching ID/EI scan.
            }
            _ => {}
        }
    }
}

fn cmyk_to_rgba(c: f32, m: f32, y: f32, k: f32, alpha: f32) -> [f32; 4] {
    [
        1.0 - (c + k).min(1.0),
        1.0 - (m + k).min(1.0),
        1.0 - (y + k).min(1.0),
        alpha,
    ]
}

fn matrix_from(operands: &[Object]) -> Option<Matrix> {
    if operands.len() < 6 {
        return None;
    }
    let n: Vec<f32> = operands.iter().filter_map(number).collect();
    if n.len() < 6 {
        return None;
    }
    Some(Matrix::new(n[0], n[1], n[2], n[3], n[4], n[5]))
}

fn apply_extgstate(
    doc: &Document,
    _pixmap: &mut Pixmap,
    resources: &Resources,
    name: &[u8],
    state: &mut State,
) {
    let Some(id) = resources.extgstates.get(name) else {
        return;
    };
    let Ok(dict) = doc.get_dictionary(*id) else {
        return;
    };
    if let Some(ca) = dict.get(b"ca").ok().and_then(number) {
        state.fill[3] = ca.clamp(0.0, 1.0);
    }
    if let Some(ca) = dict.get(b"CA").ok().and_then(number) {
        state.stroke[3] = ca.clamp(0.0, 1.0);
    }
}

/// Draw an image XObject or recurse into a form XObject.
fn draw_xobject(
    doc: &Document,
    pixmap: &mut Pixmap,
    resources: &Resources,
    name: &[u8],
    state: &mut State,
    fonts: &FontSet,
    depth: u8,
) {
    let Some(id) = resources.xobjects.get(name) else {
        return;
    };
    let Ok(Object::Stream(stream)) = doc.get_object(*id) else {
        return;
    };
    let subtype = stream.dict.get(b"Subtype").and_then(Object::as_name).ok();

    match subtype {
        Some(b"Image") => {
            let Some(image) = decode_image(doc, stream, state.fill) else {
                return;
            };
            // The unit square maps through the CTM.
            let corners = [
                state.ctm.apply((0.0, 0.0)),
                state.ctm.apply((1.0, 0.0)),
                state.ctm.apply((1.0, 1.0)),
                state.ctm.apply((0.0, 1.0)),
            ];
            let alpha = state.fill[3];
            raster::draw_image(pixmap, &image, corners, alpha);
        }
        Some(b"Form") => {
            let Ok(content) = stream.decompressed_content() else {
                return;
            };
            let Ok(ops) = lopdf::content::Content::decode(&content) else {
                return;
            };
            let matrix = stream.dict.get(b"Matrix").ok().and_then(|o| {
                o.as_array().ok().and_then(|arr| {
                    let n: Vec<f32> = arr.iter().filter_map(number).collect();
                    if n.len() >= 6 {
                        Some(Matrix::new(n[0], n[1], n[2], n[3], n[4], n[5]))
                    } else {
                        None
                    }
                })
            });

            let mut inner = state.clone();
            if let Some(m) = matrix {
                inner.ctm = state.ctm.mul(&m);
            }
            inner.path = Path::new();
            let mut stack: Vec<State> = Vec::new();
            // A form may carry its own dictionary; its text must be decoded with
            // that font table, otherwise the codes resolve against the page's
            // fonts (or nothing) and the run disappears.
            let inner_resources = stream
                .dict
                .get(b"Resources")
                .ok()
                .and_then(|o| deref_dict(doc, o))
                .map(|dict| resources_from(doc, dict));
            execute(
                doc,
                &ops.operations,
                pixmap,
                &mut inner,
                &mut stack,
                inner_resources.as_ref().unwrap_or(resources),
                fonts,
                depth + 1,
            );
        }
        _ => {}
    }
}

/// Text state for the interpreter.
#[derive(Clone)]
struct TextState {
    font: Option<Vec<u8>>,
    size: f32,
    /// Text matrix `Tm`: where the next glyph is placed. It advances with every
    /// shown string, which is what keeps `[(A) 0 (B)] TJ` from piling up.
    matrix: Matrix,
    /// Line matrix `Tlm`: the start of the current line, used by `T*`, `'`, `"`.
    line_matrix: Matrix,
    leading: f32,
    char_spacing: f32,
    word_spacing: f32,
    h_scale: f32,
    /// `Tr`: 0 fill, 1 stroke, 2 both, 3 invisible, 4-6 the same plus clip,
    /// 7 clip only. OCR layers use 3, so painting them would double every line.
    render_mode: u8,
}

impl Default for TextState {
    fn default() -> Self {
        Self {
            font: None,
            size: 0.0,
            matrix: Matrix::IDENTITY,
            line_matrix: Matrix::IDENTITY,
            leading: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            h_scale: 1.0,
            render_mode: 0,
        }
    }
}

/// Paint a PDF string.
///
/// The bytes are *codes*, not characters: a CID font stores two-byte glyph ids
/// and a subset font stores whatever the producer chose. `/ToUnicode` turns them
/// back into characters; without it a simple font is read as WinAnsi (the
/// encoding of every standard-14 font) and a composite font draws nothing rather
/// than random Latin letters. Glyphs come from an embedded program when the file
/// ships one, otherwise from a substituted system font with a per-character
/// fallback. A Type3 font has no outline at all: its glyph is a content stream,
/// which is executed with the glyph matrix as CTM.
#[allow(clippy::too_many_arguments)]
fn draw_text(
    doc: &Document,
    pixmap: &mut Pixmap,
    state: &mut State,
    text: &TextState,
    bytes: &[u8],
    fonts: &FontSet,
    resources: &Resources,
    matrix: Matrix,
    depth: u8,
) -> Matrix {
    let resource = text
        .font
        .as_ref()
        .and_then(|name| resources.fonts.get(name));
    let embedded = resource.and_then(|r| r.embedded.as_deref());
    let type3 = resource.and_then(|r| r.type3.as_ref());
    let preferred = fonts.pick(resource.map(|r| r.base.as_str()).unwrap_or_default());
    let size = if text.size.abs() < 0.01 {
        12.0
    } else {
        text.size.abs()
    };
    let h_scale = if text.h_scale.is_finite() {
        text.h_scale
    } else {
        1.0
    };
    // Modes 3 and 7 render nothing; OCR layers rely on that.
    let visible = !matches!(text.render_mode, 3 | 7);

    // (code, character, embedded glyph, is a single-byte space) per code unit.
    let decoded: Vec<(u32, Option<char>, Option<u16>, bool)> = match resource {
        Some(font) if font.is_cid => bytes
            .chunks(2)
            .map(|pair| {
                let code = u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]) as u32;
                let ch = font.char_for(code);
                (code, ch, font.glyph(code, ch), false)
            })
            .collect(),
        Some(font) => bytes
            .iter()
            .map(|&byte| {
                let code = byte as u32;
                let ch = font.char_for(code);
                (code, ch, font.glyph(code, ch), byte == b' ')
            })
            .collect(),
        None => bytes
            .iter()
            .map(|&byte| (byte as u32, win_ansi(byte), None, byte == b' '))
            .collect(),
    };

    // The pen starts where the text matrix points and is written back at the
    // end: `TJ` shows several strings in a row, and each one must continue from
    // the previous advance instead of restarting at `Tm`.
    let mut pen = matrix;

    for (code, ch, embedded_gid, is_space) in decoded {
        let mut advance = size * 0.5;

        if let Some(font) = type3 {
            if let Ok(byte) = u8::try_from(code) {
                if let Some(glyph) = font.glyph(doc, byte) {
                    if visible {
                        let mut inner = state.clone();
                        // `Tz` squeezes the glyph itself, not just the spacing.
                        inner.ctm = state
                            .ctm
                            .mul(&pen)
                            .mul(&Matrix::scale(size * h_scale, size))
                            .mul(&font.matrix);
                        inner.path = Path::new();
                        inner.uniform_fill = glyph.uniform;
                        let mut stack: Vec<State> = Vec::new();
                        execute(
                            doc,
                            &glyph.ops,
                            pixmap,
                            &mut inner,
                            &mut stack,
                            font.resources.as_ref().unwrap_or(resources),
                            fonts,
                            depth + 1,
                        );
                    }
                    if glyph.width > 0.0 {
                        advance = glyph.width * font.matrix.a * size;
                    }
                }
            }
        } else {
            // The embedded program wins when it has the glyph; otherwise a
            // system face that does. A subset without the character falls back
            // per glyph.
            let drawn = match (embedded, embedded_gid) {
                (Some(font), Some(gid)) => Some((font, gid)),
                _ => ch.and_then(|ch| fonts.resolve(preferred, ch)),
            };
            if let Some((font, gid)) = drawn {
                let upem = font.units_per_em();
                if visible {
                    let to_device = state.ctm.mul(&pen).mul(&Matrix::scale(
                        size * h_scale / upem,
                        size / upem,
                    ));
                    let mut path = Path::new();
                    for contour in font.outline(gid) {
                        if contour.len() < 2 {
                            continue;
                        }
                        let first = to_device.apply(contour[0]);
                        path.move_to(first.0, first.1);
                        for point in contour.iter().skip(1) {
                            let p = to_device.apply(*point);
                            path.line_to(p.0, p.1);
                        }
                        path.close();
                    }
                    // Modes 1/5 stroke, 2/6 do both, the rest fill.
                    if matches!(text.render_mode, 0 | 2 | 4 | 6) {
                        raster::fill(pixmap, &path, state.fill);
                    }
                    if matches!(text.render_mode, 1 | 2 | 5 | 6) {
                        let width = (state.line_width * state.ctm.stroke_scale()).max(0.4);
                        raster::stroke(pixmap, &path, state.stroke, width);
                    }
                }
                advance = font.advance(gid) / upem * size;
            }
        }

        // `Tz` scales the whole step: glyph advance, character and word spacing.
        let mut step = advance + text.char_spacing;
        if is_space {
            step += text.word_spacing;
        }
        pen = pen.mul(&Matrix::translate(step * h_scale, 0.0));
    }

    pen
}

/// WinAnsi byte -> character.
///
/// Latin-1 for 0x20-0x7E and 0xA0-0xFF; the 0x80-0x9F band is where WinAnsi
/// differs from Latin-1 (typographic quotes, dashes, the euro sign). Reading
/// that band as Latin-1 is what turned curly quotes into control characters —
/// and, once a font had no glyph for them, into missing text.
fn win_ansi(byte: u8) -> Option<char> {
    const SPECIALS: [char; 32] = [
        '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}',
        '\u{017D}', '\u{FFFD}', '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
        '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
    ];
    match byte {
        0x20..=0x7E | 0xA0..=0xFF => Some(byte as char),
        0x80..=0x9F => {
            let ch = SPECIALS[(byte - 0x80) as usize];
            (ch != '\u{FFFD}').then_some(ch)
        }
        _ => None,
    }
}

/// Decode an image XObject into RGBA.
///
/// The supported encodings cover what actually shows up in text documents:
/// DCTDecode (JPEG, passed through), FlateDecode and LZWDecode (optionally with
/// a PNG or TIFF predictor), CCITTFaxDecode (G3 1D/2D and G4) and JBIG2. A
/// stencil mask (`/ImageMask true`) is painted with the current fill colour
/// instead of black. `/SMask` is applied afterwards: without it a transparent
/// icon is painted as a solid rectangle.
fn decode_image(doc: &Document, stream: &lopdf::Stream, fill: [f32; 4]) -> Option<ImageRgba> {
    let mut image = decode_image_pixels(doc, stream, fill)?;
    apply_soft_mask(doc, stream, &mut image);
    Some(image)
}

/// Multiply an image's alpha by its `/SMask`.
///
/// The mask is a DeviceGray image of its own; it can be at a different
/// resolution than the colour image, so it is sampled with nearest neighbour.
fn apply_soft_mask(doc: &Document, stream: &lopdf::Stream, image: &mut ImageRgba) {
    let Some(id) = stream
        .dict
        .get(b"SMask")
        .ok()
        .and_then(|o| o.as_reference().ok())
    else {
        return;
    };
    let Some(mask_stream) = doc.get_object(id).ok().and_then(|o| o.as_stream().ok()) else {
        return;
    };
    // A mask has no alpha of its own: decode its luminance, not a second mask.
    let Some(mask) = decode_image_pixels(doc, mask_stream, [1.0, 1.0, 1.0, 1.0]) else {
        return;
    };
    if mask.width == 0 || mask.height == 0 {
        return;
    }
    for y in 0..image.height {
        let my = (y as u64 * mask.height as u64 / image.height as u64) as usize;
        for x in 0..image.width {
            let mx = (x as u64 * mask.width as u64 / image.width as u64) as usize;
            let mi = (my * mask.width as usize + mx) * 4;
            let ii = ((y as usize) * image.width as usize + x as usize) * 4;
            if mi + 3 >= mask.data.len() || ii + 3 >= image.data.len() {
                continue;
            }
            let coverage = mask.data[mi] as u32;
            image.data[ii + 3] = (image.data[ii + 3] as u32 * coverage / 255) as u8;
        }
    }
}

/// Whether the JPEG carries an Adobe APP14 marker with transform 2 (YCCK).
///
/// Walking the marker segments by length keeps fill bytes (`FF 00`) and stand-
/// alone markers from derailing the scan; the segment search stops at the first
/// scan (`SOS`) because APP14 always precedes the entropy-coded data.
fn jpeg_adobe_ycck(data: &[u8]) -> bool {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return false;
    }
    let mut index = 2;
    while index + 4 <= data.len() {
        if data[index] != 0xFF {
            return false;
        }
        let marker = data[index + 1];
        if marker == 0xFF || marker == 0x00 || marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            // Fill bytes and stand-alone markers carry no length.
            index += 2;
            continue;
        }
        if marker == 0xDA {
            return false;
        }
        let length = usize::from(data[index + 2]) << 8 | usize::from(data[index + 3]);
        if length < 2 || index + 2 + length > data.len() {
            return false;
        }
        if marker == 0xEE {
            let segment = &data[index + 4..index + 2 + length];
            return segment.len() >= 12 && &segment[..5] == b"Adobe" && segment[11] == 2;
        }
        index += 2 + length;
    }
    false
}

/// Decode an Adobe YCCK JPEG (APP14 transform 2) into RGBA.
///
/// Every general-purpose Rust decoder turns these into the photometric
/// inverse: it multiplies the YCC-decoded channels by the *stored* K, which
/// for Adobe's convention (the first three components are YCbCr of the
/// inverted CMY, K stored as-is) yields the ink coverage, so a scanned page
/// comes out black with white text. Photoshop / InDesign / Distiller all write
/// this flavour, and it is common enough in scanned PDFs to deserve its own
/// path.
///
/// The raw four components are decoded (output colourspace YCCK, no colour
/// conversion) and composed the way libjpeg-turbo plus the Adobe inversion do:
/// the YCC-decoded channels darken by the ink level, `rgb * (255 - K) / 255`.
fn decode_adobe_ycck(data: &[u8]) -> Option<ImageRgba> {
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;

    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::YCCK)
        .set_strict_mode(false);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(
        zune_core::bytestream::ZCursor::new(data),
        options,
    );
    decoder.decode_headers().ok()?;
    // Trust the marker only when the stream agrees.
    if decoder.input_colorspace()? != ColorSpace::YCCK {
        return None;
    }
    let (width, height) = decoder.dimensions()?;
    // JPEG dimensions fit u16, so the u32 cast cannot truncate.
    let (width, height) = (width as u32, height as u32);
    if width == 0 || height == 0 || width > 8000 || height > 8000 {
        return None;
    }
    let raw = decoder.decode().ok()?;
    if raw.len() < (width * height * 4) as usize {
        return None;
    }

    let mut image = Vec::with_capacity((width * height * 4) as usize);
    for pixel in raw.chunks_exact(4) {
        let [y, cb, cr, ink] = [pixel[0] as i32, pixel[1] as i32, pixel[2] as i32, pixel[3] as i32];
        // JFIF fixed-point YCbCr → RGB (the constants libjpeg-turbo uses).
        let r = y + ((91_881 * (cr - 128)) >> 16);
        let g = y - ((22_554 * (cb - 128)) >> 16) - ((46_802 * (cr - 128)) >> 16);
        let b = y + ((116_130 * (cb - 128)) >> 16);
        // K is stored as-is (not inverted), so the toner level is its
        // complement; the YCC-decoded channels darken by it.
        let keep = 255 - ink;
        let clamp = |value: i32| value.clamp(0, 255) as u8;
        image.push(clamp((r * keep) / 255));
        image.push(clamp((g * keep) / 255));
        image.push(clamp((b * keep) / 255));
        image.push(255);
    }

    Some(ImageRgba {
        width,
        height,
        data: image,
    })
}

/// Decode the pixels of an image XObject, without its soft mask.
pub(crate) fn decode_image_pixels(
    doc: &Document,
    stream: &lopdf::Stream,
    fill: [f32; 4],
) -> Option<ImageRgba> {
    let width = stream.dict.get(b"Width").ok().and_then(number)? as u32;
    let height = stream.dict.get(b"Height").ok().and_then(number)? as u32;
    if width == 0 || height == 0 || width > 8000 || height > 8000 {
        return None;
    }
    let filters = filter_names(stream);
    let image_mask = stream
        .dict
        .get(b"ImageMask")
        .ok()
        .and_then(|o| o.as_bool().ok())
        .unwrap_or(false);
    let paint = Paint {
        mask: image_mask,
        fill,
        inverted: decode_inverted(stream),
    };

    // JPEG: hand the original bytes to the decoder, no re-encoding anywhere —
    // except Adobe YCCK, which needs its raw components (see `decode_jpeg`).
    if filters.iter().any(|f| f == b"DCTDecode" || f == b"DCT") {
        if jpeg_adobe_ycck(&stream.content) {
            return decode_adobe_ycck(&stream.content);
        }
        let image = image::load_from_memory(&stream.content).ok()?;
        let rgba = image.to_rgba8();
        return Some(ImageRgba {
            width: rgba.width(),
            height: rgba.height(),
            data: rgba.into_raw(),
        });
    }

    // Bilevel codecs hand back a 1-bit raster, not samples: they get their own
    // path so a 4000-px-wide scan is not mistaken for a 4000-byte row.
    if let Some(index) = filters
        .iter()
        .position(|f| f == b"CCITTFaxDecode" || f == b"CCF")
    {
        let payload = payload_before(doc, stream, &filters, index)?;
        let (gray, cols, rows) = ccitt_gray(doc, stream, index, &payload, height)?;
        return Some(bilevel_rgba(&gray, cols, rows, paint));
    }
    if let Some(index) = filters
        .iter()
        .position(|f| f == b"JBIG2Decode" || f == b"JBIG2")
    {
        let payload = payload_before(doc, stream, &filters, index)?;
        let (gray, cols, rows) = jbig2_gray(doc, stream, index, &payload)?;
        return Some(bilevel_rgba(&gray, cols, rows, paint));
    }

    // Byte-oriented chain: every stage yields the input of the next one.
    let mut data = stream.content.clone();
    for (index, filter) in filters.iter().enumerate() {
        match filter.as_slice() {
            b"FlateDecode" | b"Fl" => data = inflate(&data)?,
            b"LZWDecode" | b"LZW" => {
                let early = parms(doc, stream, index)
                    .and_then(|p| p.get(b"EarlyChange").ok())
                    .and_then(|o| o.as_bool().ok())
                    .unwrap_or(true);
                data = lzw_decode(&data, early)?;
            }
            _ => return None,
        }
        if let Some(params) = parms(doc, stream, index) {
            let predictor = params
                .get(b"Predictor")
                .ok()
                .and_then(|o| o.as_i64().ok())
                .unwrap_or(1);
            if predictor > 1 {
                let colors = params
                    .get(b"Colors")
                    .ok()
                    .and_then(|o| o.as_i64().ok())
                    .unwrap_or(1)
                    .max(1) as usize;
                let bpc = params
                    .get(b"BitsPerComponent")
                    .ok()
                    .and_then(|o| o.as_i64().ok())
                    .unwrap_or(8)
                    .clamp(1, 16) as usize;
                let columns = params
                    .get(b"Columns")
                    .ok()
                    .and_then(|o| o.as_i64().ok())
                    .unwrap_or(1)
                    .max(1) as usize;
                data = undo_predictor(&data, predictor, colors, bpc, columns)?;
            }
        }
    }

    samples_to_rgba(doc, stream, &data, width, height, paint)
}

/// How a decoded raster should become pixels.
#[derive(Clone, Copy)]
struct Paint {
    /// `/ImageMask true`: painted pixels take `fill`, the rest stay transparent.
    mask: bool,
    /// Current non-stroking colour, used by stencil masks.
    fill: [f32; 4],
    /// `/Decode` lists the high value first, i.e. black and white are swapped.
    inverted: bool,
}

/// Bytes of an auxiliary stream (ToUnicode CMap, JBIG2 globals).
///
/// `decompressed_content` refuses a stream without `/Filter`, so an
/// uncompressed CMap — common in hand-written and older producers — has to be
/// taken verbatim.
fn decoded_stream_content(stream: &lopdf::Stream) -> Option<Vec<u8>> {
    if stream.dict.get(b"Filter").is_ok() {
        stream.decompressed_content().ok()
    } else {
        Some(stream.content.clone())
    }
}

/// Filter names in decoding order (a single `/Filter /Name` is a one-element
/// chain).
fn filter_names(stream: &lopdf::Stream) -> Vec<Vec<u8>> {
    match stream.dict.get(b"Filter") {
        Ok(Object::Name(name)) => vec![name.clone()],
        Ok(Object::Array(items)) => items
            .iter()
            .filter_map(|o| o.as_name().ok().map(|n| n.to_vec()))
            .collect(),
        _ => Vec::new(),
    }
}

/// `/DecodeParms` entry that belongs to `filters[index]`.
fn parms<'a>(
    doc: &'a Document,
    stream: &'a lopdf::Stream,
    index: usize,
) -> Option<&'a lopdf::Dictionary> {
    let value = stream.dict.get(b"DecodeParms").ok()?;
    match value {
        // One entry per filter, aligned by position.
        Object::Array(items) => match items.get(index)? {
            Object::Dictionary(d) => Some(d),
            Object::Reference(id) => doc.get_dictionary(*id).ok(),
            _ => None,
        },
        Object::Dictionary(d) => Some(d),
        Object::Reference(id) => doc.get_dictionary(*id).ok(),
        _ => None,
    }
}

/// Bytes a bilevel codec sees: the output of every filter before it.
///
/// A CCITT or JBIG2 stage is occasionally wrapped in Flate; feeding the raw
/// stream content would decode noise.
fn payload_before(
    doc: &Document,
    stream: &lopdf::Stream,
    filters: &[Vec<u8>],
    index: usize,
) -> Option<Vec<u8>> {
    let mut data = stream.content.clone();
    for (position, filter) in filters.iter().enumerate().take(index) {
        data = match filter.as_slice() {
            b"FlateDecode" | b"Fl" => inflate(&data)?,
            b"LZWDecode" | b"LZW" => {
                let early = parms(doc, stream, position)
                    .and_then(|p| p.get(b"EarlyChange").ok())
                    .and_then(|o| o.as_bool().ok())
                    .unwrap_or(true);
                lzw_decode(&data, early)?
            }
            _ => return None,
        };
    }
    Some(data)
}

/// `/Decode` starts at the high value, i.e. black and white are swapped.
fn decode_inverted(stream: &lopdf::Stream) -> bool {
    let Ok(Object::Array(values)) = stream.dict.get(b"Decode") else {
        return false;
    };
    let first = values.first().and_then(number);
    let second = values.get(1).and_then(number);
    matches!((first, second), (Some(a), Some(b)) if a > b)
}

/// Decode a CCITT G3/G4 stream into a 1-byte-per-pixel raster.
fn ccitt_gray(
    doc: &Document,
    stream: &lopdf::Stream,
    index: usize,
    payload: &[u8],
    image_height: u32,
) -> Option<(Vec<u8>, u32, u32)> {
    use hayro_ccitt::{DecodeSettings, Decoder, DecoderContext, EncodingMode};

    let params = parms(doc, stream, index);
    let get_int = |key: &[u8], default: i64| -> i64 {
        params
            .and_then(|p| p.get(key).ok())
            .and_then(|o| o.as_i64().ok())
            .unwrap_or(default)
    };
    let get_bool = |key: &[u8], default: bool| -> bool {
        params
            .and_then(|p| p.get(key).ok())
            .and_then(|o| o.as_bool().ok())
            .unwrap_or(default)
    };

    let k = get_int(b"K", 0);
    let settings = DecodeSettings {
        // 1728 is the fax default; PDF producers usually write it explicitly.
        columns: get_int(b"Columns", 1728).clamp(1, 20_000) as u32,
        // A `/Rows` smaller than the image height is wrong more often than the
        // image height is, so the larger value wins (same as Chromium).
        rows: (get_int(b"Rows", 0).max(i64::from(image_height))).clamp(1, 20_000) as u32,
        end_of_block: get_bool(b"EndOfBlock", true),
        end_of_line: get_bool(b"EndOfLine", false),
        rows_are_byte_aligned: get_bool(b"EncodedByteAlign", false),
        encoding: if k < 0 {
            EncodingMode::Group4
        } else if k == 0 {
            EncodingMode::Group3_1D
        } else {
            // hayro-ccitt 0.5 dropped the `k` payload: the two-dimensional mode
            // is selected by `/K > 0` alone, the value is not a decoder setting.
            EncodingMode::Group3_2D
        },
        // Lenient, as in hayro-ccitt 0.4: a scan that violates the spec is still
        // worth showing. Strict mode would reject the whole page over one bad
        // code, and the rows before the damage are correct.
        strict: false,
    };

    // `push_row` hands over change positions instead of pixels: the row starts
    // white and every even-indexed change opens a black run (T.4 §4.1.1). The
    // buffer is pre-filled white, so only black runs need painting — and a
    // coarse fax thereby costs one fill per run instead of one call per pixel.
    struct Gray<'a> {
        out: &'a mut [u8],
        width: usize,
        rows: u32,
    }
    impl Decoder for Gray<'_> {
        fn push_row(&mut self, changes: &[u32]) {
            let base = self.rows as usize * self.width;
            if base + self.width > self.out.len() {
                return;
            }
            for pair in changes.chunks(2) {
                let start = pair[0] as usize;
                let end = pair.get(1).map_or(self.width, |c| *c as usize).min(self.width);
                if start < end {
                    self.out[base + start..base + end].fill(0);
                }
            }
            self.rows += 1;
        }
    }

    let total = settings.columns as usize * settings.rows as usize;
    let mut out = vec![0xFF; total];
    let (result, rows) = {
        let mut decoder = Gray {
            out: &mut out,
            width: settings.columns as usize,
            rows: 0,
        };
        let mut context = DecoderContext::new(settings);
        let result = hayro_ccitt::decode(payload, &mut decoder, &mut context);
        (result, decoder.rows)
    };
    // Partial data is still worth showing: a truncated fax is a page, not an
    // error message, and the rows before the truncation are correct.
    if result.is_err() && rows == 0 {
        return None;
    }
    Some((out, settings.columns, settings.rows))
}

/// Decode a JBIG2 stream (with optional shared globals) into a raster.
fn jbig2_gray(
    doc: &Document,
    stream: &lopdf::Stream,
    index: usize,
    payload: &[u8],
) -> Option<(Vec<u8>, u32, u32)> {
    let globals = parms(doc, stream, index)
        .and_then(|p| p.get(b"JBIG2Globals").ok())
        .and_then(|o| o.as_reference().ok())
        .and_then(|id| doc.get_object(id).ok())
        .and_then(|o| o.as_stream().ok())
        .and_then(decoded_stream_content);

    // hayro-jbig2 0.4 replaced `Image` with `Page` + `Globals`. The new API makes
    // the two phases visible: `Globals::new` expands every pattern dictionary up
    // front, while the page is the part we can bound by size.
    let settings = hayro_jbig2::DecodeSettings::default();

    // Parse the page before touching globals: a page whose dimensions are already
    // out of range is rejected without paying for the dictionary expansion.
    let probe = hayro_jbig2::Page::new_embedded(payload, None, &settings).ok()?;
    let (width, height) = (probe.width(), probe.height());
    drop(probe);
    if width == 0 || height == 0 || width > 20_000 || height > 20_000 {
        return None;
    }

    // `Globals::new` decodes all pattern dictionaries eagerly, and that expansion
    // does not depend on the page size: a crafted stream can pull hundreds of MiB
    // out of a few kilobytes (CWE-400). A real scan's globals stream is a few
    // hundred KiB, so refuse anything oversized and let the page fail as a skipped
    // image instead of exhausting memory. Bounding the expansion itself would need
    // accounting inside the crate; recorded in AGENTS 1.2.
    const MAX_GLOBALS: usize = 4 * 1024 * 1024;
    let globals = match globals.as_deref() {
        None => None,
        Some(data) if data.len() <= MAX_GLOBALS => hayro_jbig2::Globals::new(data, &settings).ok(),
        // Dictionaries were supplied but are too large to expand. Dropping them and
        // decoding anyway would paint whatever the missing symbols leave behind, so
        // skip the image instead of showing a wrong one.
        Some(_) => return None,
    };
    let page = hayro_jbig2::Page::new_embedded(payload, globals.as_ref(), &settings).ok()?;

    struct Gray {
        out: Vec<u8>,
        index: usize,
    }
    impl hayro_jbig2::Decoder for Gray {
        fn push_pixel(&mut self, black: bool) {
            if self.index < self.out.len() && black {
                self.out[self.index] = 0;
            }
            self.index += 1;
        }
        fn push_pixel_chunk(&mut self, black: bool, chunk_count: u32) {
            let count = chunk_count as usize * 8;
            let end = (self.index + count).min(self.out.len());
            if black {
                self.out[self.index..end].fill(0);
            }
            self.index = end;
        }
        fn next_line(&mut self) {}
    }

    let mut decoder = Gray {
        out: vec![0xFF; width as usize * height as usize],
        index: 0,
    };
    page.decode(&mut decoder).ok()?;
    Some((decoder.out, width, height))
}

/// Turn a 1-byte-per-pixel black/white raster into RGBA.
///
/// For a stencil mask the "painted" pixels take the current fill colour and the
/// rest stay transparent, which is how scanned logos and signatures are stored.
fn bilevel_rgba(gray: &[u8], width: u32, height: u32, paint: Paint) -> ImageRgba {
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);
    let ink = [
        (paint.fill[0] * 255.0).clamp(0.0, 255.0) as u8,
        (paint.fill[1] * 255.0).clamp(0.0, 255.0) as u8,
        (paint.fill[2] * 255.0).clamp(0.0, 255.0) as u8,
    ];
    for &value in gray.iter().take(width as usize * height as usize) {
        let mut dark = value < 128;
        if paint.inverted {
            dark = !dark;
        }
        if paint.mask {
            if dark {
                data.extend_from_slice(&[ink[0], ink[1], ink[2], 255]);
            } else {
                data.extend_from_slice(&[0, 0, 0, 0]);
            }
        } else if dark {
            data.extend_from_slice(&[0, 0, 0, 255]);
        } else {
            data.extend_from_slice(&[255, 255, 255, 255]);
        }
    }
    ImageRgba {
        width,
        height,
        data,
    }
}

/// Unpack 8-bit and sub-byte samples, then map them through the colour space.
fn samples_to_rgba(
    doc: &Document,
    stream: &lopdf::Stream,
    plain: &[u8],
    width: u32,
    height: u32,
    paint: Paint,
) -> Option<ImageRgba> {
    let bits = stream
        .dict
        .get(b"BitsPerComponent")
        .ok()
        .and_then(number)
        .unwrap_or(8.0)
        .clamp(1.0, 16.0) as u32;
    if paint.mask && bits != 1 {
        return None;
    }
    if paint.mask {
        let samples = unpack_samples(plain, width, height, 1, bits)?;
        // A mask has one component and paints where the sample is "on".
        let gray: Vec<u8> = samples.iter().map(|&s| 255 - s).collect();
        return Some(bilevel_rgba(&gray, width, height, paint));
    }

    let space = resolve_space(doc, stream).unwrap_or(Space::Rgb);
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);

    // Indexed colour: the samples are palette indices, not components, so they
    // must not be scaled to 0-255 on the way out.
    if let Space::Indexed {
        base,
        lookup,
        hival,
    } = &space
    {
        let indices = unpack_indices(plain, width, height, bits)?;
        let per_entry = base.components();
        for index in indices {
            let entry = (index as usize).min(*hival);
            let start = entry * per_entry;
            // A truncated palette is a broken file; white keeps the page legible
            // instead of painting whatever bytes follow.
            if start + per_entry > lookup.len() {
                data.extend_from_slice(&[255, 255, 255, 255]);
                continue;
            }
            push_sample(&mut data, base, &lookup[start..start + per_entry], false);
        }
        return Some(ImageRgba {
            width,
            height,
            data,
        });
    }

    let components = space.components();
    let samples = unpack_samples(plain, width, height, components, bits)?;
    match components {
        1 => {
            for &value in &samples {
                let mut value = value;
                if paint.inverted {
                    value = 255 - value;
                }
                data.extend_from_slice(&[value, value, value, 255]);
            }
        }
        4 => {
            for chunk in samples.chunks_exact(4) {
                let mut c = [chunk[0], chunk[1], chunk[2], chunk[3]];
                if paint.inverted {
                    // Inverting CMYK means inverting all four inks.
                    c = [255 - c[0], 255 - c[1], 255 - c[2], 255 - c[3]];
                }
                let k = c[3] as f32 / 255.0;
                for &ink in &c[..3] {
                    let v = ink as f32 / 255.0;
                    data.push(((1.0 - (v + k).min(1.0)) * 255.0) as u8);
                }
                data.push(255);
            }
        }
        _ => {
            for chunk in samples.chunks_exact(3) {
                data.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
        }
    }
    Some(ImageRgba {
        width,
        height,
        data,
    })
}

/// An image's colour space, as far as decoding samples needs it.
#[derive(Clone)]
enum Space {
    Gray,
    Rgb,
    Cmyk,
    /// Palette image: samples index `lookup`, `base` describes each entry.
    Indexed {
        base: Box<Space>,
        lookup: Vec<u8>,
        hival: usize,
    },
}

impl Space {
    fn components(&self) -> usize {
        match self {
            Space::Gray => 1,
            Space::Rgb => 3,
            Space::Cmyk => 4,
            Space::Indexed { .. } => 1,
        }
    }
}

/// Resolve `/ColorSpace`, following references and the array forms that carry
/// an embedded profile or a palette.
fn resolve_space(doc: &Document, stream: &lopdf::Stream) -> Option<Space> {
    space_from(doc, stream.dict.get(b"ColorSpace").ok()?, 0)
}

fn space_from(doc: &Document, value: &Object, depth: u8) -> Option<Space> {
    if depth > 4 {
        return None;
    }
    match value {
        Object::Name(name) => Some(match name.as_slice() {
            b"DeviceGray" | b"G" | b"CalGray" => Space::Gray,
            b"DeviceCMYK" | b"CMYK" => Space::Cmyk,
            // DeviceRGB and any unknown named space: three components is the
            // only other thing an image stream can be here.
            _ => Space::Rgb,
        }),
        Object::Reference(id) => doc
            .get_object(*id)
            .ok()
            .and_then(|object| space_from(doc, object, depth + 1)),
        Object::Array(items) => match items.first() {
            Some(Object::Name(kind)) => match kind.as_slice() {
                b"ICCBased" => {
                    let dict = items.get(1).and_then(|o| deref_dict(doc, o))?;
                    Some(
                        match dict.get(b"N").ok().and_then(|o| o.as_i64().ok()).unwrap_or(3) {
                            1 => Space::Gray,
                            4 => Space::Cmyk,
                            _ => Space::Rgb,
                        },
                    )
                }
                b"Indexed" | b"I" => {
                    let base = space_from(doc, items.get(1)?, depth + 1)?;
                    // A palette over a palette is invalid; accepting it would
                    // index one byte as if it were three and panic.
                    if matches!(base, Space::Indexed { .. }) {
                        return None;
                    }
                    let hival = items.get(2).and_then(number).unwrap_or(255.0) as usize;
                    let lookup = match items.get(3)? {
                        Object::String(bytes, _) => bytes.clone(),
                        Object::Reference(id) => doc
                            .get_object(*id)
                            .ok()
                            .and_then(|o| o.as_stream().ok())
                            .and_then(decoded_stream_content)?,
                        _ => return None,
                    };
                    Some(Space::Indexed {
                        base: Box::new(base),
                        lookup,
                        hival,
                    })
                }
                b"CalRGB" | b"Lab" => Some(Space::Rgb),
                // Separation / DeviceN need a tint transform; painting the raw
                // samples would put noise on the page.
                b"Separation" | b"DeviceN" => None,
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// Append one colour entry (RGB, already 8-bit) to the pixel buffer.
fn push_sample(data: &mut Vec<u8>, space: &Space, bytes: &[u8], inverted: bool) {
    match space {
        Space::Gray => {
            let mut value = bytes[0];
            if inverted {
                value = 255 - value;
            }
            data.extend_from_slice(&[value, value, value, 255]);
        }
        Space::Cmyk => {
            let mut c = [bytes[0], bytes[1], bytes[2], bytes[3]];
            if inverted {
                c = [255 - c[0], 255 - c[1], 255 - c[2], 255 - c[3]];
            }
            let k = c[3] as f32 / 255.0;
            for &ink in &c[..3] {
                let v = ink as f32 / 255.0;
                data.push(((1.0 - (v + k).min(1.0)) * 255.0) as u8);
            }
            data.push(255);
        }
        _ => data.extend_from_slice(&[bytes[0], bytes[1], bytes[2], 255]),
    }
}

/// Unpack palette indices without scaling them: index 3 must stay 3.
fn unpack_indices(plain: &[u8], width: u32, height: u32, bits: u32) -> Option<Vec<u8>> {
    unpack_low_bits(plain, width, height, 1, bits)
}

/// Expand samples of `bits` width into one byte per sample (high bit first).
fn unpack_samples(
    plain: &[u8],
    width: u32,
    height: u32,
    components: usize,
    bits: u32,
) -> Option<Vec<u8>> {
    let count = width as usize * height as usize * components;
    if bits == 8 {
        if plain.len() < count {
            return None;
        }
        return Some(plain[..count].to_vec());
    }
    if bits > 8 {
        // 16-bit samples are extremely rare in page content; scaling them down
        // by taking the high byte keeps the image recognisable.
        if plain.len() < count * 2 {
            return None;
        }
        return Some(plain.chunks_exact(2).take(count).map(|c| c[0]).collect());
    }

    let raw = unpack_low_bits(plain, width, height, components, bits)?;
    let max = ((1u32 << bits) - 1) as f32;
    Some(
        raw.iter()
            .map(|&value| (value as f32 / max * 255.0).round() as u8)
            .collect(),
    )
}

/// Unpack sub-byte samples row by row.
///
/// Each row starts on a byte boundary and its tail padding is not part of the
/// next row. Reading the buffer as one continuous bit stream shifted every row
/// that was not a whole number of bytes wide — which is most 1-bit masks and
/// narrow palette images.
fn unpack_low_bits(
    plain: &[u8],
    width: u32,
    height: u32,
    components: usize,
    bits: u32,
) -> Option<Vec<u8>> {
    if bits == 0 || bits > 8 {
        return None;
    }
    let row_samples = width as usize * components;
    let row_bytes = (row_samples * bits as usize).div_ceil(8);
    let per_byte = (8 / bits) as usize;
    let mask = ((1u32 << bits) - 1) as u8;
    let mut out = Vec::with_capacity(row_samples * height as usize);
    for row in 0..height as usize {
        let start = row * row_bytes;
        if start + row_bytes > plain.len() {
            return None;
        }
        let mut taken = 0usize;
        for &byte in &plain[start..start + row_bytes] {
            for slot in 0..per_byte {
                if taken == row_samples {
                    break;
                }
                out.push((byte >> (8 - bits * (slot as u32 + 1))) & mask);
                taken += 1;
            }
            if taken == row_samples {
                break;
            }
        }
        if taken != row_samples {
            return None;
        }
    }
    Some(out)
}

/// Undo a PNG (`10..=15`) or TIFF (`2`) predictor, row by row.
fn undo_predictor(
    data: &[u8],
    predictor: i64,
    colors: usize,
    bits: usize,
    columns: usize,
) -> Option<Vec<u8>> {
    let bpp = (colors * bits).div_ceil(8);
    let row_len = (columns * colors * bits).div_ceil(8);
    if bpp == 0 || row_len == 0 {
        return None;
    }

    if predictor == 2 {
        // TIFF: each sample is stored as the delta to the previous one.
        if bits != 8 {
            return None;
        }
        let mut out = data.to_vec();
        for row in out.chunks_mut(row_len) {
            for index in bpp..row.len() {
                row[index] = row[index].wrapping_add(row[index - bpp]);
            }
        }
        return Some(out);
    }

    // PNG predictors carry a filter-type byte in front of every row.
    let stride = row_len + 1;
    let rows = data.len() / stride;
    let mut out = Vec::with_capacity(rows * row_len);
    let mut previous = vec![0u8; row_len];
    for row_index in 0..rows {
        let start = row_index * stride;
        let filter = data[start];
        let row = &data[start + 1..start + stride];
        let mut current = vec![0u8; row_len];
        for index in 0..row_len {
            let raw = row[index] as i32;
            let left = if index >= bpp {
                current[index - bpp] as i32
            } else {
                0
            };
            let up = previous[index] as i32;
            let up_left = if index >= bpp {
                previous[index - bpp] as i32
            } else {
                0
            };
            let value = match filter {
                0 => raw,
                1 => raw + left,
                2 => raw + up,
                3 => raw + (left + up) / 2,
                4 => {
                    // Paeth
                    let p = left + up - up_left;
                    let pa = (p - left).abs();
                    let pb = (p - up).abs();
                    let pc = (p - up_left).abs();
                    if pa <= pb && pa <= pc {
                        raw + left
                    } else if pb <= pc {
                        raw + up
                    } else {
                        raw + up_left
                    }
                }
                _ => return None,
            };
            current[index] = value as u8;
        }
        out.extend_from_slice(&current);
        previous = current;
    }
    Some(out)
}

/// zlib/inflate decode.
fn inflate(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(data)
        .read_to_end(&mut out)
        .ok()?;
    Some(out)
}

/// PDF LZW decode (`/EarlyChange` chooses between the two code-width rules).
fn lzw_decode(data: &[u8], early_change: bool) -> Option<Vec<u8>> {
    use weezl::{decode::Decoder, BitOrder};
    let mut decoder = if early_change {
        // PDF's default is the TIFF variant, which widens one symbol sooner.
        Decoder::with_tiff_size_switch(BitOrder::Msb, 8)
    } else {
        Decoder::new(BitOrder::Msb, 8)
    };
    decoder.decode(data).ok()
}

#[cfg(test)]
mod tests {
    use super::{jpeg_adobe_ycck, parse_to_unicode};

    /// Marker walk: an Adobe APP14 with transform 2 is YCCK, transform 0 is
    /// plain CMYK, and a file without the marker is neither.
    #[test]
    fn adobe_ycck_marker_is_detected_by_transform() {
        let app14 = |transform: u8| {
            let mut data = vec![0xFF, 0xD8];
            // SOI, then APP14: FF EE <len=14> "Adobe" ver(2) flags(4) transform.
            data.extend_from_slice(&[0xFF, 0xEE, 0x00, 0x0E]);
            data.extend_from_slice(b"Adobe");
            data.extend_from_slice(&[0x64, 0x00, 0x00, 0x00, 0x00, 0x00, transform]);
            // A scan header and some payload, so the walk has somewhere to go.
            data.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0x11, 0x00]);
            data
        };
        assert!(jpeg_adobe_ycck(&app14(2)));
        assert!(!jpeg_adobe_ycck(&app14(0)));
        assert!(!jpeg_adobe_ycck(&app14(1)));

        // No APP14 at all.
        let plain = [0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x11, 0x00];
        assert!(!jpeg_adobe_ycck(&plain));
        // Fill bytes inside the marker stream must not derail the walk.
        let mut padded = vec![0xFF, 0xD8, 0xFF, 0x00, 0xFF, 0x00];
        padded.extend_from_slice(&app14(2)[2..]);
        assert!(jpeg_adobe_ycck(&padded));
        // Not a JPEG at all.
        assert!(!jpeg_adobe_ycck(b"not a jpeg"));
    }

    /// The count in front of `beginbfchar` / `beginbfrange` is a word, not a
    /// source code. Reading it as one shifted every pair by a token, so codes
    /// resolved to the neighbouring character or to nothing.
    #[test]
    fn to_unicode_skips_section_counts() {
        let cmap = b"/CIDInit /ProcSet findresource begin\n\
            2 beginbfchar\n\
            <0011> <0030>\n\
            <01DA> <300A>\n\
            endbfchar\n\
            1 beginbfrange\n\
            <0041> <0043> <4E2D>\n\
            endbfrange\n";
        let map = parse_to_unicode(cmap);
        assert_eq!(map.get(&0x0011), Some(&'0'));
        assert_eq!(map.get(&0x01DA), Some(&'\u{300A}'));
        assert_eq!(map.get(&0x0041), Some(&'中'));
        assert_eq!(map.get(&0x0042), Some(&'丮'));
        assert_eq!(map.get(&0x0043), Some(&'丯'));
    }

    /// A malformed range may declare billions of codes. Expanding it would
    /// hang the renderer, so an implausible span is skipped instead.
    #[test]
    fn to_unicode_rejects_absurd_ranges() {
        let cmap = b"1 beginbfrange\n<0000> <FFFFFFFF> <0041>\nendbfrange\n";
        assert!(parse_to_unicode(cmap).is_empty());
    }

    /// The array form of `bfrange` lists destinations explicitly instead of
    /// incrementing one base character.
    #[test]
    fn to_unicode_reads_bfrange_arrays() {
        let cmap = b"1 beginbfrange\n<0050> <0051> [<0061> <0062>]\nendbfrange\n";
        let map = parse_to_unicode(cmap);
        assert_eq!(map.get(&0x0050), Some(&'a'));
        assert_eq!(map.get(&0x0051), Some(&'b'));
    }
}
