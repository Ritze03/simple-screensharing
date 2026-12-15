use ash::vk;
use std::fmt;

/// Every failure of this crate. Nothing in the crate panics on a failure; callers decide what a failure means (the streamer drops motion data, the
/// viewer drops frame generation), none of them may stop the share or the playback.
#[derive(Debug)]
pub enum Error {
    /// No Vulkan loader or no usable device (no GPU, no matching GPU, a missing device extension): `framegen` is unavailable here.
    Unsupported(String),
    /// A Vulkan call failed (the call's name and its result).
    Vulkan(&'static str, vk::Result),
    /// The library refused (initialisation, an estimate or a synthesis), with its reason where it gave one.
    Library(String),
    /// A [`crate::Field`] does not fit this viewer's block grid or frame size.
    WrongGrid { expected: (u16, u16), got: (u16, u16) },
    /// A [`crate::Field`] or its packed words are malformed.
    InvalidField(String),
    /// An input frame (a DMA-BUF, a plane layout, a size) the sender cannot take.
    InvalidFrame(String),
    /// An I/O error (the pipeline cache file).
    Io(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported(s) => write!(f, "frame generation unsupported: {s}"),
            Error::Vulkan(call, r) => write!(f, "vulkan {call} failed: {r:?}"),
            Error::Library(s) => write!(f, "frame generation library: {s}"),
            Error::WrongGrid { expected, got } => write!(f, "motion field grid {}x{} does not match the viewer's {}x{}", got.0, got.1, expected.0, expected.1),
            Error::InvalidField(s) => write!(f, "invalid motion field: {s}"),
            Error::InvalidFrame(s) => write!(f, "invalid frame: {s}"),
            Error::Io(e) => write!(f, "i/o: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub(crate) fn vk_err(call: &'static str) -> impl FnOnce(vk::Result) -> Error {
    move |r| Error::Vulkan(call, r)
}
