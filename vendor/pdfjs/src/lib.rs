//! PDF.js and the page around it, which show PDFs. They run like the scripts of any page, in the
//! process that has the PDF.

/// The page. `NONCE` stands for a value that nobody can guess, which lets its script run.
pub const PAGE: &str = include_str!("page.html");

/// One of the files that the page needs.
pub fn file(name: &str) -> Option<&'static [u8]> {
    Some(include!(concat!(env!("OUT_DIR"), "/files.rs")))
}
