//! A page of setup that changes while it is open, because a program that setup
//! started goes on meanwhile. A [`Question`](super::Question) can't do that: it
//! stays as it was asked until the person answers.

use std::fmt;
use std::sync::Arc;

use qrcodegen::QrCode;
use zeroize::Zeroizing;

/// The code with which another device adds this computer: a picture for a phone's
/// camera, and digits to type. Whoever sees it can use it, so `Debug` shows neither.
#[derive(Clone, PartialEq, Eq)]
pub struct AddCode(Arc<Parts>);

#[derive(PartialEq, Eq)]
struct Parts {
    digits: Zeroizing<String>,
    picture: Option<QrCode>,
}

impl AddCode {
    /// `picture` is the text that the camera reads. Without a picture, for example
    /// because the text is too long for one, the digits are still there.
    pub fn new(digits: &str, picture: &str) -> Self {
        Self(Arc::new(Parts {
            digits: Zeroizing::new(digits.to_owned()),
            picture: crate::pairing::encode(picture).ok(),
        }))
    }

    /// The digits in groups of four, as a person reads and types them.
    pub fn digits(&self) -> Zeroizing<String> {
        let mut grouped = Zeroizing::new(String::with_capacity(self.0.digits.len() * 5 / 4 + 1));
        for (index, digit) in self.0.digits.chars().enumerate() {
            if index > 0 && index % 4 == 0 {
                grouped.push(' ');
            }
            grouped.push(digit);
        }
        grouped
    }

    pub fn picture(&self) -> Option<&QrCode> {
        self.0.picture.as_ref()
    }
}

impl fmt::Debug for AddCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AddCode(…)")
    }
}

/// What the page shows now. With a code it shows the code and how to use it, and
/// otherwise its `lines`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Page {
    pub title: String,
    /// The sentence that matters most, in bold above the lines.
    pub lead: Option<String>,
    /// The text, with empty lines between paragraphs.
    pub lines: Vec<String>,
    pub code: Option<AddCode>,
    /// Empty while there is nothing to choose.
    pub choices: Vec<String>,
    /// The choice the cursor is on.
    pub selected: usize,
}

impl Page {
    pub fn new(title: &str, lines: &[&str], choices: &[&str]) -> Self {
        Self {
            title: title.to_owned(),
            lead: None,
            lines: lines.iter().map(|line| (*line).to_owned()).collect(),
            code: None,
            choices: choices.iter().map(|choice| (*choice).to_owned()).collect(),
            selected: 0,
        }
    }
}

/// The text can hold the address of a sign-in, which is for the person only.
impl fmt::Debug for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Page")
            .field("title", &self.title)
            .field("code", &self.code)
            .field("choices", &self.choices)
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}
