//! Prints pages. The engine draws each sheet as it does on the screen, and the system gets pictures of
//! them. In a PDF, the text lies over them, so that it can be selected. It's only numbers there, for
//! letters without a shape, so programs for printing get no fonts or pictures that a website made.

mod text;

use std::cell::RefCell;
#[cfg(any(windows, test))]
use std::io::Read;
use std::io::Write;
use std::mem;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use euclid::Scale;
use flate2::Compression;
#[cfg(any(windows, test))]
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use servo::{JSValue, WebView};
use servo_constellation_traits::{PRINTED_TEXT, PrintedWord};
use winit::dpi::PhysicalSize;

use crate::downloads;

#[cfg_attr(target_os = "linux", path = "printing/linux.rs")]
#[cfg_attr(target_os = "macos", path = "printing/macos.rs")]
#[cfg_attr(windows, path = "printing/windows.rs")]
mod system;

pub use system::{default_paper, print};

/// Puts the document into the Downloads folder, and returns what to tell the person.
pub fn save(mut document: Document) -> String {
    let pdf = document.pdf();
    match downloads::keep(&document.title, "pdf", &pdf) {
        Ok(name) => format!("“{name}” is in your Downloads folder."),
        Err(reason) => format!("The page couldn't be saved: {reason}."),
    }
}

/// How many threads write something that the person wants to have.
static WRITERS: Mutex<usize> = Mutex::new(0);
static HAS_WRITTEN: Condvar = Condvar::new();

/// Exists while a PDF is made and written, or while the system gets the sheets from the browser itself,
/// as on Windows.
pub struct Writing(());

impl Writing {
    /// Call it before the thread starts.
    pub fn begin() -> Self {
        *WRITERS.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        Self(())
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        *WRITERS.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        HAS_WRITTEN.notify_all();
    }
}

/// Call this when the browser closes. It waits until everything is written, or a part would be missing in
/// the file or on the paper.
pub fn finish() {
    let writers = WRITERS.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = HAS_WRITTEN.wait_timeout_while(writers, LONGEST_WRITE, |writers| *writers > 0);
}

/// Nothing keeps the browser for longer, such as a disk that has hung.
const LONGEST_WRITE: Duration = Duration::from_secs(300);

/// In dots per inch.
const DENSITY: f32 = 300.0;
/// CSS counts 96 pixels for an inch.
const PIXELS: f32 = 96.0;
/// The sizes of paper are in points.
const POINTS: f32 = 72.0;
/// Around a page, in points. It's one centimetre.
const MARGIN: f32 = 28.35;
/// How long a page can take to get ready for one sheet.
const PATIENCE: Duration = Duration::from_secs(20);
/// How long the first sheet waits for pictures that haven't loaded yet. One slow server doesn't stop
/// the rest.
const PATIENCE_FOR_PICTURES: Duration = Duration::from_secs(5);
const MOST_SHEETS: usize = 300;
/// How many bytes the text of one sheet may have on its way here.
const LONGEST_TEXT: usize = 5_000_000;
/// How much memory the sheets may need, in bytes. Noise can't be packed, and has 26 MB on each.
const MOST_BYTES: usize = 1_000_000_000;
/// How far a page is made smaller if it's too wide for the paper.
const SMALLEST: f64 = 0.5;
/// So many rows that are all alike lie between two lines of text.
const GAP: usize = 4;

/// Tells the page that the person has decided, and how to look like on the screen again.
pub const DONE: &str = "document.servoSetPrinting(false)";
/// The viewer for PDFs says how many sheets it has, and draws them itself. It has none as long as the PDF
/// isn't open. On paper, nothing sticks to the edge of the window.
const BEGIN: &str = "(() => {
    const at = [scrollX, scrollY];
    scrollTo({ left: 0, top: 0, behavior: 'instant' });
    const isPdf = document.servoSetPrinting(true);
    return [...at, isPdf ? 1 : 0, isPdf ? self.pdfForPrint?.count ?? 0 : 0];
})()";

/// The size of a sheet, in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Paper {
    pub width: f32,
    pub height: f32,
}

impl Paper {
    pub const A4: Self = Self {
        width: 595.3,
        height: 841.9,
    };
    #[cfg(any(not(target_os = "macos"), test))]
    pub const LETTER: Self = Self {
        width: 612.0,
        height: 792.0,
    };
}

/// A picture of what is on one sheet, with three bytes for each dot, packed with zlib.
pub struct Sheet {
    pub width: usize,
    pub height: usize,
    pub packed: Vec<u8>,
    is_empty: bool,
    words: Vec<PrintedWord>,
}

#[cfg(any(windows, test))]
impl Sheet {
    /// Always as many as the size says.
    fn dots(&self) -> Vec<u8> {
        let mut dots = Vec::new();
        // It was packed here, so it can't be damaged.
        let _ = ZlibDecoder::new(&*self.packed).read_to_end(&mut dots);
        dots.resize(self.width * self.height * 3, 255);
        dots
    }
}

/// What goes to the printer.
pub struct Document {
    pub title: String,
    pub paper: Paper,
    /// Where the pictures begin, from the left and from the top.
    pub margin: f32,
    pub sheets: Vec<Sheet>,
}

/// What the page has answered.
enum News {
    Numbers(Vec<f64>),
    Picture {
        width: usize,
        height: usize,
        bytes: Vec<u8>,
    },
    Words(Vec<PrintedWord>),
    Failed,
}

enum Step {
    Begin,
    /// The page scrolls to the next sheet, and says how large it is.
    Look,
    Draw,
    /// The page says which words are on this picture.
    Read(Vec<u8>),
}

pub enum State {
    Working,
    Done,
    /// It's a PDF already.
    IsPdf,
    Failed(&'static str),
}

/// Takes pictures of one page. Until it ends, the page is as large as the paper.
pub struct Job {
    pub page: WebView,
    /// The person wants a PDF, and no paper.
    pub is_file: bool,
    /// The page has to answer until then.
    end: Instant,
    /// Until when to wait for pictures, and when to look again whether they are there.
    pictures_end: Instant,
    looks_again: Option<Instant>,
    title: String,
    paper: Paper,
    margin: f32,
    step: Step,
    news: Rc<RefCell<Option<News>>>,
    wake: Rc<dyn Fn()>,
    /// How the page was before.
    scrolled: (f64, f64),
    /// Dots for each pixel of CSS.
    scale: f64,
    is_shrunk: bool,
    /// Zero if it isn't a PDF.
    pdf_sheets: usize,
    /// Where the next sheet begins, in pixels of CSS.
    top: f64,
    /// Where the page really is, and its height, which may not grow without an end.
    at: f64,
    height: Option<f64>,
    sheets: Vec<JoinHandle<Sheet>>,
    /// How many bytes they have, with those that aren't packed yet.
    bytes: Arc<AtomicUsize>,
}

impl Job {
    pub fn begin(
        page: WebView,
        title: String,
        paper: Paper,
        is_file: bool,
        wake: impl Fn() + 'static,
    ) -> Self {
        let job = Self {
            page,
            is_file,
            end: Instant::now() + PATIENCE,
            pictures_end: Instant::now() + PATIENCE_FOR_PICTURES,
            looks_again: None,
            title,
            paper,
            margin: MARGIN,
            step: Step::Begin,
            news: Rc::default(),
            wake: Rc::new(wake),
            scrolled: (0.0, 0.0),
            scale: f64::from(DENSITY / PIXELS),
            is_shrunk: false,
            pdf_sheets: 0,
            top: 0.0,
            at: 0.0,
            height: None,
            sheets: Vec::new(),
            bytes: Arc::default(),
        };
        job.ask(BEGIN, numbers);
        job
    }

    pub fn number(&self) -> usize {
        self.sheets.len() + 1
    }

    fn ask(&self, script: &str, read: fn(JSValue) -> News) {
        let (news, wake) = (self.news.clone(), self.wake.clone());
        self.page.evaluate_javascript(script, move |answer| {
            news.replace(Some(answer.map_or(News::Failed, read)));
            wake();
        });
    }

    /// In dots.
    fn size(&self) -> PhysicalSize<u32> {
        let dots = |length: f32| ((length - 2.0 * self.margin) * DENSITY / POINTS).round() as u32;
        PhysicalSize::new(dots(self.paper.width), dots(self.paper.height))
    }

    /// When to call `go_on`, also if the page says nothing.
    pub fn next(&self) -> Instant {
        self.looks_again.unwrap_or(self.end)
    }

    /// Goes on if the page has answered.
    pub fn go_on(&mut self) -> State {
        if self
            .looks_again
            .take_if(|at| Instant::now() >= *at)
            .is_some()
        {
            self.look();
        }
        let Some(news) = self.news.take() else {
            return if Instant::now() < self.end {
                State::Working
            } else {
                State::Failed("The page didn't get ready for printing.")
            };
        };
        match (mem::replace(&mut self.step, Step::Draw), news) {
            (Step::Begin, News::Numbers(numbers)) => {
                let [left, top, is_pdf, pdf_sheets] = numbers[..] else {
                    return State::Failed(NO_ANSWER);
                };
                self.scrolled = (left, top);
                self.pdf_sheets = pdf_sheets.clamp(0.0, MOST_SHEETS as f64) as usize;
                if is_pdf > 0.0 {
                    if self.is_file {
                        return State::IsPdf;
                    }
                    if self.pdf_sheets == 0 {
                        return State::Failed("This PDF isn't open yet.");
                    }
                    // PDFs have margins of their own.
                    self.margin = 0.0;
                }
                self.page.set_page_zoom(1.0);
                self.page
                    .set_hidpi_scale_factor(Scale::new(self.scale as f32));
                self.page.resize(self.size());
                self.look();
                State::Working
            }
            (Step::Look, News::Numbers(numbers)) => {
                let [room, at, width, height, missing] = numbers[..] else {
                    return State::Failed(NO_ANSWER);
                };
                let now = Instant::now();
                if missing > 0.0 && self.sheets.is_empty() && now < self.pictures_end {
                    self.step = Step::Look;
                    self.looks_again = Some(now + Duration::from_millis(100));
                } else {
                    self.see(room, at, width, height);
                }
                State::Working
            }
            (
                Step::Draw,
                News::Picture {
                    width,
                    height,
                    bytes,
                },
            ) => {
                let size = self.size();
                if (width, height) != (size.width as usize, size.height as usize) {
                    return State::Failed(NO_ANSWER);
                }
                self.step = Step::Read(bytes);
                self.ask(PRINTED_TEXT, words);
                State::Working
            }
            // Without its text, a sheet is still good for paper.
            (Step::Read(bytes), News::Words(words)) => self.take(bytes, words),
            (Step::Read(bytes), News::Failed) => self.take(bytes, Vec::new()),
            _ => State::Failed(NO_ANSWER),
        }
    }

    /// Everything that a page answers here can be made up. It can only spoil its own sheets with it.
    fn look(&mut self) {
        self.step = Step::Look;
        let go = if self.pdf_sheets > 0 {
            format!("self.pdfForPrint.show({})", self.number())
        } else {
            format!(
                "scrollTo({{ left: 0, top: {}, behavior: 'instant' }})",
                self.top
            )
        };
        let room = self.room();
        self.ask(
            &format!(
                "(() => {{
                if (Math.abs(innerWidth - {room}) < 1.5) {go};
                const page = document.scrollingElement ?? document.documentElement;
                const missing = [...document.querySelectorAll('img')].filter(it => !it.complete);
                return [innerWidth, scrollY, page.scrollWidth, page.scrollHeight, missing.length];
            }})()"
            ),
            numbers,
        );
    }

    /// How wide the page is on paper, in pixels of CSS.
    fn room(&self) -> f64 {
        f64::from(self.size().width) / self.scale
    }

    fn see(&mut self, room: f64, at: f64, width: f64, height: f64) {
        if (room - self.room()).abs() >= 1.5 {
            // The page hasn't heard of its new size yet.
            return self.look();
        }
        if self.pdf_sheets == 0 && !self.is_shrunk && width > room + 1.0 {
            self.is_shrunk = true;
            self.scale *= (room / width).max(SMALLEST);
            self.page
                .set_hidpi_scale_factor(Scale::new(self.scale as f32));
            return self.look();
        }
        // Pictures that load late make a page longer, but some pages never end.
        let first = *self.height.get_or_insert(height);
        self.height = Some(height.clamp(first, first * 1.5));
        self.at = at;
        self.step = Step::Draw;
        let (news, wake) = (self.news.clone(), self.wake.clone());
        self.page.take_screenshot(None, move |picture| {
            news.replace(Some(picture.map_or(News::Failed, |picture| {
                let (width, height) = picture.dimensions();
                News::Picture {
                    width: width as usize,
                    height: height as usize,
                    bytes: picture.into_raw(),
                }
            })));
            wake();
        });
    }

    fn take(&mut self, mut bytes: Vec<u8>, mut words: Vec<PrintedWord>) -> State {
        let size = self.size();
        let (width, height) = (size.width as usize, size.height as usize);
        let mut seen = 0;
        let is_last = if self.pdf_sheets > 0 {
            self.number() == self.pdf_sheets
        } else {
            // At the end of the page, there is some of the last sheet above.
            let above = ((self.top - self.at) * self.scale).round();
            seen = above.clamp(0.0, (height - 1) as f64) as usize;
            let left = (self.height.unwrap_or_default() - self.top) * self.scale;
            let room = height - seen;
            // Pages round where they are and how high they are, so two pixels can seem to be left.
            let is_last = left <= room as f64 + 2.0 * self.scale;
            let rows = width * 4;
            bytes.drain(..seen * rows);
            let end = if is_last {
                left.round().max(1.0) as usize
            } else {
                cut(&bytes, rows, room)
            };
            bytes.truncate(end * rows);
            self.top += end as f64 / self.scale;
            is_last
        };
        text::place(
            &mut words,
            self.scale as f32,
            seen,
            width,
            bytes.len() / 4 / width,
        );
        let text = words.iter().map(|word| size_of_val(word) + word.0.len());
        self.bytes.fetch_add(text.sum(), Ordering::Relaxed);
        let (all, own) = (self.bytes.clone(), bytes.len());
        let sum = all.fetch_add(own, Ordering::Relaxed) + own;
        self.sheets.push(thread::spawn(move || {
            let sheet = pack(width, &bytes, words);
            drop(bytes);
            all.fetch_add(sheet.packed.len(), Ordering::Relaxed);
            all.fetch_sub(own, Ordering::Relaxed);
            sheet
        }));
        if is_last {
            return State::Done;
        }
        if sum > MOST_BYTES {
            // Drawing can be faster than packing.
            while self.sheets.iter().any(|sheet| !sheet.is_finished()) {
                thread::sleep(Duration::from_millis(10));
            }
        }
        let is_full = self.bytes.load(Ordering::Relaxed) > MOST_BYTES;
        if self.sheets.len() == MOST_SHEETS || is_full {
            return State::Failed("This page is too long to be printed.");
        }
        self.end = Instant::now() + PATIENCE;
        self.look();
        State::Working
    }

    /// Shows the page as it was before. Its zoom has to be back already, and its size comes back
    /// together with the window's.
    pub fn end(self) -> Unpacked {
        let (left, top) = self.scrolled;
        let pdf = "self.pdfForPrint?.show(0)";
        self.page.evaluate_javascript(
            format!("{pdf}; scrollTo({{ left: {left}, top: {top}, behavior: 'instant' }}); {DONE}"),
            |_| {},
        );
        Unpacked {
            title: self.title,
            paper: self.paper,
            margin: self.margin,
            sheets: self.sheets,
        }
    }
}

const NO_ANSWER: &str = "This page can't be printed.";

/// The sheets are still being packed.
pub struct Unpacked {
    title: String,
    paper: Paper,
    margin: f32,
    sheets: Vec<JoinHandle<Sheet>>,
}

impl Unpacked {
    /// Waits for the sheets, so not in the window's own thread. Nothing if one is missing.
    pub fn finish(self) -> Option<Document> {
        let sheets: Result<Vec<_>, _> = self.sheets.into_iter().map(JoinHandle::join).collect();
        let mut sheets = sheets.ok()?;
        // Pages often end with some empty room.
        while sheets.len() > 1 && sheets.last().is_some_and(|sheet| sheet.is_empty) {
            sheets.pop();
        }
        Some(Document {
            title: self.title,
            paper: self.paper,
            margin: self.margin,
            sheets,
        })
    }
}

fn numbers(answer: JSValue) -> News {
    let JSValue::Array(values) = answer else {
        return News::Failed;
    };
    let number = |value| match value {
        JSValue::Number(number) if number.is_finite() => Some(number.clamp(0.0, 1e9)),
        _ => None,
    };
    let numbers: Option<Vec<_>> = values.into_iter().map(number).collect();
    numbers.map_or(News::Failed, News::Numbers)
}

fn words(answer: JSValue) -> News {
    let words = match answer {
        JSValue::String(text) if text.len() < LONGEST_TEXT => serde_json::from_str(&text).ok(),
        _ => None,
    };
    words.map_or(News::Failed, News::Words)
}

/// Where a sheet ends, in rows: between two lines of text near its lower end, if there are any.
fn cut(bytes: &[u8], row: usize, rows: usize) -> usize {
    let row = |number: usize| &bytes[number * row..(number + 1) * row];
    let mut alike = 0;
    for number in (rows * 3 / 4..rows).rev() {
        if number > 0 && row(number) == row(number - 1) {
            alike += 1;
            if alike == GAP {
                return (number + GAP / 2).max(1);
            }
        } else {
            alike = 0;
        }
    }
    rows
}

fn zlib(bytes: &[u8]) -> Vec<u8> {
    let mut packed = ZlibEncoder::new(Vec::new(), Compression::fast());
    // Writing into memory can't fail.
    let _ = packed.write_all(bytes);
    let mut packed = packed.finish().unwrap_or_default();
    packed.shrink_to_fit();
    packed
}

/// Puts the picture on white paper, and packs it.
fn pack(width: usize, bytes: &[u8], words: Vec<PrintedWord>) -> Sheet {
    let mut dots = Vec::with_capacity(bytes.len() / 4 * 3);
    for dot in bytes.as_chunks::<4>().0 {
        let [red, green, blue, alpha] = *dot;
        // The colours are already as weak as what is behind them is strong.
        dots.extend([red, green, blue].map(|part| part.saturating_add(255 - alpha)));
    }
    let packed = zlib(&dots);
    Sheet {
        width,
        height: bytes.len() / 4 / width.max(1),
        packed,
        is_empty: dots.iter().all(|part| *part == 255),
        words,
    }
}

impl Document {
    /// A PDF with one picture on each page, and its text over it. It takes the sheets, so that they
    /// aren't there twice.
    pub fn pdf(&mut self) -> Vec<u8> {
        let sheets = mem::take(&mut self.sheets);
        let bytes: usize = sheets.iter().map(|sheet| sheet.packed.len()).sum();
        // Growing would copy all of it.
        let mut pdf = Vec::with_capacity(bytes + 1000 * (sheets.len() + 1));
        pdf.extend(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n");
        let mut places = Vec::new();
        let mut add = |head: String, data: Option<&[u8]>| {
            places.push(pdf.len());
            pdf.extend(format!("{} 0 obj\n{head}\n", places.len()).bytes());
            if let Some(data) = data {
                pdf.extend(b"stream\n");
                pdf.extend(data);
                pdf.extend(b"\nendstream\n");
            }
            pdf.extend(b"endobj\n");
        };
        let count = sheets.len();
        let title: String = (self.title.encode_utf16())
            .map(|unit| format!("{unit:04X}"))
            .collect();
        add("<< /Type /Catalog /Pages 2 0 R >>".into(), None);
        let pages: String = (0..count)
            .map(|it| format!("{} 0 R ", 4 + 3 * it))
            .collect();
        add(
            format!("<< /Type /Pages /Count {count} /Kids [ {pages}] >>"),
            None,
        );
        add(format!("<< /Title <FEFF{title}> >>"), None);
        let letters = text::Letters::of(&sheets);
        let fonts = 4 + 3 * count;
        let Paper { width, height } = self.paper;
        for (number, sheet) in sheets.into_iter().enumerate() {
            let (content, picture) = (5 + 3 * number, 6 + 3 * number);
            add(
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Contents \
                     {content} 0 R /Resources << /XObject << /P {picture} 0 R >> /Font {fonts} 0 R >> >>"
                ),
                None,
            );
            let points = |dots: usize| dots as f32 * POINTS / DENSITY;
            let (wide, high) = (points(sheet.width), points(sheet.height));
            // A PDF counts from the bottom.
            let bottom = height - self.margin - high;
            let mut content = format!("q {wide} 0 0 {high} {} {bottom} cm /P Do Q", self.margin);
            content += &letters.show(&sheet.words, self.margin, bottom + high);
            let content = zlib(content.as_bytes());
            add(
                format!("<< /Filter /FlateDecode /Length {} >>", content.len()),
                Some(&content),
            );
            add(
                format!(
                    "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB \
                     /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>",
                    sheet.width,
                    sheet.height,
                    sheet.packed.len()
                ),
                Some(&sheet.packed),
            );
        }
        for (head, data) in letters.fonts(fonts) {
            add(head, data.as_deref());
        }
        let start = pdf.len();
        let size = places.len() + 1;
        pdf.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
        for place in places {
            pdf.extend(format!("{place:010} 00000 n \n").bytes());
        }
        let end = format!(
            "trailer\n<< /Size {size} /Root 1 0 R /Info 3 0 R >>\nstartxref\n{start}\n%%EOF\n"
        );
        pdf.extend(end.bytes());
        pdf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE: [u8; 4] = [255; 4];
    const BLACK: [u8; 4] = [0, 0, 0, 255];

    /// Pictures of two dots in a row. Each letter is one row.
    fn picture(rows: &str) -> Vec<u8> {
        let row = |(number, letter)| match letter {
            // Text looks different in each row.
            't' if number % 2 == 0 => [BLACK, WHITE],
            't' => [WHITE, BLACK],
            '|' => [WHITE, BLACK],
            _ => [WHITE, WHITE],
        };
        rows.chars().enumerate().flat_map(row).flatten().collect()
    }

    fn cut_of(rows: &str) -> usize {
        cut(&picture(rows), 8, rows.len())
    }

    #[test]
    fn the_end_waits_for_what_is_written() {
        let writing = Writing::begin();
        let has_written = Arc::new(Mutex::new(false));
        let other = has_written.clone();
        thread::spawn(move || {
            let _writing = writing;
            thread::sleep(Duration::from_millis(200));
            *other.lock().unwrap() = true;
        });
        finish();
        assert!(*has_written.lock().unwrap());
    }

    #[test]
    fn sheets_end_between_two_lines() {
        assert_eq!(cut_of("tttttttttttttttttttttttt.....ttt"), 27);
        // The last of these gaps.
        assert_eq!(cut_of("tttttttttttttttttttttttt.....t......"), 34);
        // The side of a table doesn't matter, and rows that are too close together do.
        assert_eq!(cut_of("tttttttttttttttttttttttt||||||tt"), 28);
        assert_eq!(cut_of("tttttttttttttttttttttttttttt...t"), 32);
        // Nobody wants a sheet that is mostly empty.
        assert_eq!(cut_of("ttt.......tttttttttttttttttttttt"), 32);
    }

    #[test]
    fn pictures_are_on_white_paper() {
        let empty = pack(2, &[[0, 0, 0, 0], WHITE].concat(), Vec::new());
        assert!(empty.is_empty);
        let sheet = pack(1, &[BLACK, [10, 0, 0, 100]].concat(), Vec::new());
        assert_eq!((sheet.width, sheet.height), (1, 2));
        assert!(!sheet.is_empty);
        assert_eq!(sheet.dots(), [0, 0, 0, 165, 155, 155]);
    }

    #[test]
    fn a_pdf_says_where_its_parts_are() {
        let words = vec![("Hi ".into(), [0.0, 0.0, 1.0, 1.0])];
        let sheets = vec![
            pack(2, &picture("t."), Vec::new()),
            pack(2, &picture("t"), words),
        ];
        let title = "A (title) ü".into();
        let mut document = Document {
            title,
            paper: Paper::A4,
            margin: MARGIN,
            sheets,
        };
        let pdf = document.pdf();
        let find = |wanted: &[u8]| pdf.windows(wanted.len()).position(|it| it == wanted);
        let table = find(b"xref\n0 14\n").unwrap();
        let text = String::from_utf8_lossy(&pdf[table..]);
        assert!(text.contains(&format!("startxref\n{table}\n")), "{text}");
        for (number, line) in text.lines().skip(3).take(13).enumerate() {
            let place: usize = line[..10].parse().unwrap();
            assert!(pdf[place..].starts_with(format!("{} 0 obj\n", number + 1).as_bytes()));
        }
        assert!(find(b"<FEFF00410020002800740069").is_some());
    }
}
