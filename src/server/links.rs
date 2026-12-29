//! Links in HTML pages of servers that do not know that clients see them below another path.

/// Attributes that contain an address.
const ATTRIBUTES: [&[u8]; 13] = [
    b"action",
    b"background",
    b"cite",
    b"codebase",
    b"data",
    b"formaction",
    b"href",
    b"icon",
    b"longdesc",
    b"manifest",
    b"poster",
    b"profile",
    b"src",
];
/// The contents of these elements are not HTML.
const RAW: [&[u8]; 4] = [b"script", b"style", b"textarea", b"title"];
/// Longer names are none of the above.
const MAX_NAME: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Text,
    /// After `<`.
    Open,
    /// Inside of `<!...>`. Counts how much of the start of a comment was found.
    Declaration(u8),
    /// Counts how much of `-->` was found.
    Comment(u8),
    Tag,
    /// Between attributes.
    Space,
    Attribute,
    /// After the name of an attribute.
    Equals,
    /// Before the value of an attribute.
    Start,
    /// After the first slash of an address, which is not written yet.
    Slash(Option<u8>),
    /// The quote that ends the value, if there is one.
    Value(Option<u8>),
    /// Counts how much of the end tag was found.
    Raw(usize),
}

/// Adds a prefix to absolute paths. A page can arrive in any number of pieces.
pub(super) struct Rewriter {
    prefix: String,
    state: State,
    /// The present tag, in lower case.
    tag: Vec<u8>,
    is_end: bool,
    /// The present attribute, in lower case.
    attribute: Vec<u8>,
}

impl Rewriter {
    pub(super) fn new(prefix: String) -> Self {
        Self {
            prefix,
            state: State::Text,
            tag: Vec::new(),
            is_end: false,
            attribute: Vec::new(),
        }
    }

    pub(super) fn add(&mut self, input: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(input.len());
        for byte in input {
            self.state = self.next(*byte, &mut output);
            if !matches!(self.state, State::Slash(_)) {
                output.push(*byte);
            }
        }
        output
    }

    /// What is left at the end of the page.
    pub(super) fn finish(&mut self) -> &'static [u8] {
        match std::mem::replace(&mut self.state, State::Text) {
            State::Slash(_) => b"/",
            _ => b"",
        }
    }

    fn next(&mut self, byte: u8, output: &mut Vec<u8>) -> State {
        let is_space = byte.is_ascii_whitespace();
        match self.state {
            State::Text if byte == b'<' => State::Open,
            State::Text => State::Text,
            State::Open => match byte {
                b'!' => State::Declaration(0),
                b'/' => {
                    self.is_end = true;
                    self.tag.clear();
                    State::Tag
                }
                _ if byte.is_ascii_alphabetic() => {
                    self.is_end = false;
                    self.tag = vec![byte.to_ascii_lowercase()];
                    State::Tag
                }
                b'<' => State::Open,
                _ => State::Text,
            },
            State::Declaration(found) => match (found, byte) {
                (_, b'>') => State::Text,
                (0, b'-') => State::Declaration(1),
                (1, b'-') => State::Comment(0),
                // Not a comment.
                _ => State::Declaration(2),
            },
            State::Comment(found) => match (found, byte) {
                (2, b'>') => State::Text,
                (_, b'-') => State::Comment((found + 1).min(2)),
                _ => State::Comment(0),
            },
            State::Tag | State::Space | State::Equals if byte == b'>' => self.end_tag(),
            State::Tag if is_space || byte == b'/' => State::Space,
            State::Tag => {
                append(&mut self.tag, byte);
                State::Tag
            }
            State::Space | State::Equals if is_space => self.state,
            State::Space if byte == b'/' => State::Space,
            State::Equals if byte == b'=' => State::Start,
            State::Space | State::Equals => {
                self.attribute = vec![byte.to_ascii_lowercase()];
                State::Attribute
            }
            State::Attribute => match byte {
                b'=' => State::Start,
                b'>' => self.end_tag(),
                b'/' => State::Space,
                _ if is_space => State::Equals,
                _ => {
                    append(&mut self.attribute, byte);
                    State::Attribute
                }
            },
            State::Start => match byte {
                _ if is_space => State::Start,
                b'>' => self.end_tag(),
                b'"' | b'\'' => State::Value(Some(byte)),
                _ => self.value(None, byte),
            },
            // The first character decides. Afterwards, the name of the attribute is empty.
            State::Value(quote) if !self.attribute.is_empty() => self.value(quote, byte),
            State::Value(quote) => self.inside(quote, byte),
            State::Slash(quote) => {
                // Two slashes start the name of another host.
                if byte != b'/' {
                    output.extend(self.prefix.as_bytes());
                }
                output.push(b'/');
                self.inside(quote, byte)
            }
            State::Raw(found) => self.raw(found, byte),
        }
    }

    /// Handle the first character of a value.
    fn value(&mut self, quote: Option<u8>, byte: u8) -> State {
        let is_address = ATTRIBUTES.contains(&self.attribute.as_slice());
        self.attribute.clear();
        if byte == b'/' && is_address {
            State::Slash(quote)
        } else {
            self.inside(quote, byte)
        }
    }

    fn inside(&mut self, quote: Option<u8>, byte: u8) -> State {
        match quote {
            Some(quote) if byte == quote => State::Space,
            None if byte.is_ascii_whitespace() => State::Space,
            None if byte == b'>' => self.end_tag(),
            _ => State::Value(quote),
        }
    }

    fn end_tag(&self) -> State {
        if !self.is_end && RAW.contains(&self.tag.as_slice()) {
            State::Raw(0)
        } else {
            State::Text
        }
    }

    /// Look for the end tag of the present element.
    fn raw(&mut self, found: usize, byte: u8) -> State {
        let expected = match found {
            0 => b'<',
            1 => b'/',
            _ => match self.tag.get(found - 2) {
                Some(expected) => *expected,
                None if byte == b'>' => return State::Text,
                None if byte.is_ascii_whitespace() || byte == b'/' => {
                    self.is_end = true;
                    return State::Space;
                }
                None => return State::Raw(0),
            },
        };
        if byte.to_ascii_lowercase() == expected {
            State::Raw(found + 1)
        } else {
            State::Raw(usize::from(byte == b'<'))
        }
    }
}

fn append(name: &mut Vec<u8>, byte: u8) {
    if name.len() < MAX_NAME {
        name.push(byte.to_ascii_lowercase());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_get_the_prefix_wherever_the_page_is_cut() {
        for (page, expected) in [
            (r#"<a href="/x">/y</a>"#, r#"<a href="/p/x">/y</a>"#),
            (r#"<a href="/">"#, r#"<a href="/p/">"#),
            (
                "<IMG alt='/a' SRC = '/x.png' /><br/>",
                "<IMG alt='/a' SRC = '/p/x.png' /><br/>",
            ),
            (
                "<form action=/x method=post><p a=/x>",
                "<form action=/p/x method=post><p a=/x>",
            ),
            ("<a href=/>x</a>", "<a href=/p/>x</a>"),
            (
                "<script src=\"/a.js\">\"<a href='/x'>\"</script><a href='/x'>",
                "<script src=\"/p/a.js\">\"<a href='/x'>\"</script><a href='/p/x'>",
            ),
            (
                "<!-- <a href='/x'> --><!doctype html><a href='/x'>",
                "<!-- <a href='/x'> --><!doctype html><a href='/p/x'>",
            ),
            ("1 < 2 <a hidden href='/x'>", "1 < 2 <a hidden href='/p/x'>"),
        ] {
            for size in 1..=page.len() {
                assert_eq!(rewrite(page, size), expected, "pieces of {size}");
            }
        }
        for page in [
            "<a href='//host/x'><a href='x/y'><a href=''><a href='https://host/x'>",
            "<a href='x' title='/x'><a href=\"x'/y\"><a href = >",
            "<a href='/",
            "text only /x",
        ] {
            assert_eq!(rewrite(page, 3), page);
        }
    }

    fn rewrite(page: &str, size: usize) -> String {
        let mut rewriter = Rewriter::new("/p".to_owned());
        let pieces = page.as_bytes().chunks(size);
        let mut output: Vec<u8> = pieces.flat_map(|piece| rewriter.add(piece)).collect();
        output.extend(rewriter.finish());
        String::from_utf8(output).expect("text")
    }
}
