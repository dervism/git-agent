//! The scans of plain text, a line at a time: a line read once for every side that takes it, the
//! lines a private key's block runs across, and the windows of a line too long to scan whole.

use super::key_block::{
    KeyBlock, KeyBlockFacts, LongLineFacts, LongLineScan, Taken, is_key_data, is_key_header,
    key_data_of, starts_key_block,
};
use super::rules::replace_secrets;
use super::{Matched, PRIVATE_KEY, REDACTED, Redacted, Secret};
use crate::safe_text::without_hidden;
use crate::secrets::finding::{Change, Finding, Place};
use crate::secrets::fingerprint::{Fingerprint, Fingerprinting};
use std::cell::OnceCell;
use std::fmt;

/// What a line of text that isn't part of a diff does, such as a message's or a file's: it's
/// published as it is, so a secret on it is added.
const PLAIN: Change = Change::Added;

/// A line cleaned of hidden characters and read once for every side that takes it: whether it's
/// a private key's data or a header of a key's, its key data, its secrets replaced, and whether it
/// then ends with a key's BEGIN line, each worked out the first time a side needs it, so that a
/// line is read once however many sides take it. Each side in a key's block still hashes the
/// line's key data into its own print, in one piece.
pub(super) struct ScannedLine<'l> {
    original: &'l str,
    visible: String,
    data: OnceCell<bool>,
    key_data: OnceCell<Vec<u8>>,
    header: OnceCell<bool>,
    replaced: OnceCell<(String, Vec<Matched>)>,
    begins_key: OnceCell<bool>,
}

impl<'l> ScannedLine<'l> {
    /// `original`, read. The patterns see it without hidden characters, since a secret with an
    /// invisible character inside matches none.
    pub(super) fn of(original: &'l str) -> Self {
        Self {
            original,
            visible: without_hidden(original).text,
            data: OnceCell::new(),
            key_data: OnceCell::new(),
            header: OnceCell::new(),
            replaced: OnceCell::new(),
            begins_key: OnceCell::new(),
        }
    }

    /// The line with its secrets replaced, and what the rules matched.
    fn replaced(&self) -> &(String, Vec<Matched>) {
        self.replaced.get_or_init(|| {
            let mut matched = Vec::new();
            (replace_secrets(&self.visible, &mut matched), matched)
        })
    }

    /// What the rules matched on the line.
    fn into_matched(self) -> Vec<Matched> {
        self.replaced();
        self.replaced
            .into_inner()
            .map(|(_, matched)| matched)
            .unwrap_or_default()
    }

    /// What a side finds on the line when it takes it as `taken`.
    pub(super) fn secrets(&self, taken: Taken) -> Vec<Secret> {
        match taken {
            Taken::MoreOfAKey => Vec::new(),
            Taken::Key => vec![Secret::key()],
            Taken::Text => self
                .replaced()
                .1
                .iter()
                .map(|matched| matched.secret.clone())
                .collect(),
        }
    }

    /// The line as it goes on when taken as `taken`: left out, as its key's one [`REDACTED`]
    /// line, as the visible text where it held a secret, or as it was, so that the model sees its
    /// hidden characters escaped.
    pub(super) fn text(&self, taken: Taken) -> Option<String> {
        match taken {
            Taken::MoreOfAKey => None,
            Taken::Key => {
                let end = self.visible.trim_end_matches(['\r', '\n']).len();
                Some(format!("{REDACTED}{}", &self.visible[end..]))
            }
            Taken::Text => {
                let (text, matched) = self.replaced();
                Some(if matched.is_empty() {
                    self.original.to_owned()
                } else {
                    text.clone()
                })
            }
        }
    }
}

impl KeyBlockFacts for ScannedLine<'_> {
    fn is_data(&self) -> bool {
        *self.data.get_or_init(|| is_key_data(&self.visible))
    }

    fn is_header(&self) -> bool {
        *self.header.get_or_init(|| is_key_header(&self.visible))
    }

    fn begins_key(&self) -> bool {
        *self
            .begins_key
            .get_or_init(|| starts_key_block(&self.replaced().0))
    }

    fn feed_data(&self, print: &mut Fingerprinting) {
        print.feed(self.key_data.get_or_init(|| key_data_of(&self.visible)));
    }
}

/// A line that holds what look like secrets.
#[derive(Clone, PartialEq)]
pub struct SecretLine {
    /// Its number, counted from 1.
    pub number: usize,
    /// The line, or for a private key every line of its data, since keys of one type can
    /// begin with the same line.
    pub text: String,
    pub secrets: Vec<Secret>,
}

impl fmt::Debug for SecretLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretLine")
            .field("number", &self.number)
            .field("secrets", &self.secrets)
            .finish_non_exhaustive()
    }
}

/// The lines of `lines` that hold secrets, scanned with the rules a diff's lines get, a private
/// key's block across lines included.
pub fn secret_lines(lines: impl IntoIterator<Item = String>) -> Vec<SecretLine> {
    let mut scan = LineScan::default();
    let mut found = lines.into_iter().enumerate().fold(
        Vec::new(),
        |mut found: Vec<SecretLine>, (index, text)| {
            match scan.line(&text) {
                Held::MoreOfAKey => {
                    if let Some(key) = found.last_mut() {
                        key.text.push('\n');
                        key.text.push_str(&text);
                    }
                }
                held => found.extend(held.secrets().map(|secrets| SecretLine {
                    number: index + 1,
                    text,
                    secrets,
                })),
            }
            found
        },
    );
    let secrets = found.iter_mut().flat_map(|line| &mut line.secrets);
    give_prints(secrets, scan.finish());
    found
}

/// Gives the private keys among `secrets`, all a reader found in order, the `prints` their blocks
/// gave, by their slots.
pub fn give_prints<'s>(
    secrets: impl IntoIterator<Item = &'s mut Secret>,
    mut prints: Vec<(usize, Fingerprint)>,
) {
    prints.sort_unstable_by_key(|(slot, _)| *slot);
    let mut prints = prints.into_iter().peekable();
    for (slot, secret) in secrets.into_iter().enumerate() {
        if let Some((_, print)) = prints.next_if(|(waiting, _)| *waiting == slot) {
            debug_assert_eq!(secret.kind, PRIVATE_KEY, "a print's slot is a key's");
            secret.print = print;
        }
    }
    debug_assert!(prints.next().is_none(), "every print has a key's slot");
}

/// What a line holds, as far as secrets go, when lines are scanned one after another.
#[derive(Debug, PartialEq)]
pub enum Held {
    Secrets(Vec<Secret>),
    /// A private key's data, where it begins: the key, whose print [`LineScan::finish`] gives.
    Key,
    /// More of the data of a private key, which belongs to the line the key's data began on.
    MoreOfAKey,
    Nothing,
}

impl Held {
    /// What a line holds that isn't more of a key: these `secrets`, or nothing.
    fn of(secrets: Vec<Secret>) -> Self {
        if secrets.is_empty() {
            Self::Nothing
        } else {
            Self::Secrets(secrets)
        }
    }

    /// How many secrets the line holds.
    fn count(&self) -> usize {
        match self {
            Self::Secrets(secrets) => secrets.len(),
            Self::Key => 1,
            Self::MoreOfAKey | Self::Nothing => 0,
        }
    }

    /// The secrets the line holds, a key's with a print that waits for its block, if it holds any.
    pub fn secrets(self) -> Option<Vec<Secret>> {
        match self {
            Self::Secrets(secrets) => Some(secrets),
            Self::Key => Some(vec![Secret::key()]),
            Self::MoreOfAKey | Self::Nothing => None,
        }
    }
}

/// Scans lines one after another, as [`secret_lines`] does, carrying a private key's block
/// across them. It numbers the secrets the lines hold in order, and [`LineScan::finish`] gives
/// each key's print by that number, its slot.
#[derive(Default)]
pub struct LineScan {
    block: KeyBlock,
    /// How many secrets the lines so far held: the slot of the next one.
    slot: usize,
}

impl LineScan {
    /// What `line`, the next line, holds.
    pub fn line(&mut self, line: &str) -> Held {
        let line = ScannedLine::of(line);
        let taken = self.block.take(&line, PLAIN);
        self.held(taken, || line.secrets(Taken::Text))
    }

    /// What a line taken as `taken` holds, `text` the secrets it holds as text; a key on it waits
    /// at the next slot.
    fn held(&mut self, taken: Taken, text: impl FnOnce() -> Vec<Secret>) -> Held {
        let held = match self.block.wait_if_key(taken, self.slot) {
            Taken::MoreOfAKey => Held::MoreOfAKey,
            Taken::Key => Held::Key,
            Taken::Text => Held::of(text()),
        };
        self.slot += held.count();
        held
    }

    /// Ends the lines, which cuts off a key's block still open, and gives the private keys' prints
    /// by their slots: where they are among all the secrets the lines held, in order.
    pub fn finish(mut self) -> Vec<(usize, Fingerprint)> {
        self.block.end();
        self.block.take_prints()
    }

    /// Starts on the next line, too long to scan whole: it's to be scanned in windows, all its
    /// pieces fed to the [`LongLineScan`], and given to [`LineScan::end_long_line`].
    pub fn start_long_line(&self) -> LongLineScan {
        self.block.start_long_line()
    }

    /// What the long line `line` holds, now that its `windows` have been scanned.
    pub fn end_long_line(&mut self, line: LongLineScan, windows: Windows) -> Held {
        let facts = LongLineFacts::of(line, windows.ends_with_begin);
        debug_assert_eq!(facts.len(), 1, "a long line of one text, on its one side");
        let taken = self.block.take(&facts[0], PLAIN);
        self.held(taken, || windows.secrets)
    }
}

/// What the windows of a line too long to scan whole found: its secrets, and whether, with them
/// replaced, the line ends with a private key's BEGIN line, as its last window tells.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Windows {
    pub secrets: Vec<Secret>,
    pub ends_with_begin: bool,
}

/// What a window of a long line holds when it's scanned as a line on its own: what the rules
/// match, and whether, its secrets replaced, it ends with a private key's BEGIN line.
pub struct WindowScan {
    pub matched: Vec<Matched>,
    pub ends_with_begin: bool,
}

/// What `text`, a window of a long line, holds when it's scanned as a line on its own.
pub fn scan_window(text: &str) -> WindowScan {
    let line = ScannedLine::of(text);
    let ends_with_begin = line.begins_key();
    WindowScan {
        matched: line.into_matched(),
        ends_with_begin,
    }
}

/// What the rules match in `text`, scanned as a line on its own.
pub fn matched_in(text: &str) -> Vec<Matched> {
    ScannedLine::of(text).into_matched()
}

/// Replaces the secrets in plain text, such as a commit message. Findings are at `place`.
pub fn text(text: &str, place: &Place) -> Redacted {
    let mut block = KeyBlock::default();
    let mut out = String::with_capacity(text.len());
    let mut secrets = Vec::new();
    for line in text.split_inclusive('\n') {
        let line = ScannedLine::of(line);
        let taken = block.take(&line, PLAIN);
        let taken = block.wait_if_key(taken, secrets.len());
        secrets.extend(line.secrets(taken));
        if let Some(content) = line.text(taken) {
            out.push_str(&content);
        }
    }
    block.end();
    give_prints(&mut secrets, block.take_prints());
    let findings = secrets
        .into_iter()
        .map(|secret| Finding {
            place: place.clone(),
            line: None,
            change: PLAIN,
            print: secret.print,
            kind: secret.kind,
        })
        .collect();
    Redacted {
        text: out,
        findings,
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{key_of, text_print};
    use super::*;
    use crate::git::CommitId;
    use crate::secrets::fingerprint::Key;
    use crate::secrets::test_support::{key_begin, key_end, noise};

    #[test]
    fn code_that_mentions_a_key_marker_is_not_a_key() {
        let code = format!(
            "if pem.starts_with(\"-----BEGIN {}-----\") {{\n    return decode(pem);\n}}\n",
            "PRIVATE KEY"
        );
        assert_eq!(text(&code, &Place::text("test")).text, code);
        let message = format!(
            "expected '-----BEGIN {}-----'\\\n    , found something else\n",
            "PRIVATE KEY"
        );
        assert_eq!(text(&message, &Place::text("test")).text, message);
        assert!(text(&message, &Place::text("test")).findings.is_empty());
    }

    /// A key's BEGIN or END line, put together so this file doesn't look like
    /// it holds a key.
    fn marker(word: &str) -> String {
        format!("-----{word} RSA PRIVATE KEY-----")
    }

    #[test]
    fn replaces_keys_written_into_string_literals() {
        let (begin, end, data) = (marker("BEGIN"), marker("END"), noise(64));
        let code =
            format!("const KEY: &str = \"{begin}\\n\\\n{data}\\n\\\n{data}\\n\\\n{end}\";\n");
        let result = text(&code, &Place::text("test"));
        assert_eq!(
            result.text,
            format!("const KEY: &str = \"{begin}\\n\\\n{REDACTED}\n{end}\";\n")
        );
        assert_eq!(result.findings.len(), 1);
    }

    #[test]
    fn keeps_the_headers_of_encrypted_keys() {
        let key = format!(
            "{}\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,{}\n\n{}\n{}\n",
            marker("BEGIN"),
            noise(32).to_uppercase(),
            noise(64),
            marker("END")
        );
        let result = text(&key, &Place::text("test"));
        assert!(result.text.contains("Proc-Type: 4,ENCRYPTED\n"));
        assert!(result.text.contains(&format!("\n{REDACTED}\n-----END")));
        assert!(!result.text.contains(&noise(64)));
    }

    /// A key's finding holds all of its data, since keys of one type can begin alike.
    #[test]
    fn keeps_a_private_keys_whole_data_with_its_line() {
        let lines = [
            "x = 1".to_owned(),
            key_begin("OPENSSH"),
            "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9u".to_owned(),
            "A".repeat(64),
            key_end("OPENSSH"),
            format!("token = ghp_{}", noise(36)),
        ];

        let found = secret_lines(lines.clone());

        let numbers: Vec<usize> = found.iter().map(|line| line.number).collect();
        assert_eq!(numbers, [3, 6]);
        assert_eq!(found[0].text, format!("{}\n{}", lines[2], lines[3]));
        let key = &found[0].secrets;
        assert_eq!((key.len(), key[0].kind.as_str()), (1, "private key"));
        assert_eq!(
            key[0].print,
            text_print(&lines[1..=4].join("\n")),
            "its block closed"
        );
        assert_eq!(found[1].text, lines[5]);
        assert!(secret_lines(Vec::new()).is_empty());
    }

    #[test]
    fn names_the_text_in_findings_for_plain_text() {
        let result = text(
            &format!("fix: rotate the key\n\nold key: sk-proj-{}\n", noise(40)),
            &Place::Message(Some(CommitId::of("1a2b3c4"))),
        );
        assert_eq!(
            result.text,
            format!("fix: rotate the key\n\nold key: {REDACTED}\n")
        );
        assert_eq!(result.findings.len(), 1);
        assert_eq!(
            result.findings[0].place.to_string(),
            "commit 1a2b3c4 message"
        );
        assert_eq!(result.findings[0].line, None);
    }

    /// A secret of `kind`, whose text is its kind.
    fn secret(kind: &str) -> Secret {
        Secret {
            kind: kind.to_owned(),
            print: Key::for_run().of(kind.as_bytes()),
        }
    }

    /// Takes a long line, of `pieces`, whose windows found secrets of `kinds`, the way the line
    /// readers do.
    fn long(scan: &mut LineScan, pieces: &[&str], kinds: &[&str]) -> Held {
        let mut line = scan.start_long_line();
        pieces.iter().for_each(|piece| line.feed(piece.as_bytes()));
        let windows = Windows {
            secrets: kinds.iter().map(|kind| secret(kind)).collect(),
            ends_with_begin: scan_window(pieces[pieces.len() - 1]).ends_with_begin,
        };
        scan.end_long_line(line, windows)
    }

    /// In a private key's block, a long line all of key data is the key where its data starts,
    /// and holds nothing more after that, whatever its windows found; one that isn't holds what
    /// its windows found and ends the block; and a block begins after a long line whose end is a
    /// BEGIN line.
    #[test]
    fn takes_a_long_line_in_a_key_block_by_all_of_it() {
        let begin = key_begin("OPENSSH");
        let key = || Held::Key;
        let found = |kind: &str| Held::Secrets(vec![secret(kind)]);
        let mut scan = LineScan::default();
        scan.line(&begin);
        assert_eq!(long(&mut scan, &["AAAA", "BBBB"], &["x"]), key());
        assert_eq!(long(&mut scan, &["CCCC", "DDDD"], &["x"]), Held::MoreOfAKey);
        assert_eq!(long(&mut scan, &["EEEE", " ghp"], &["y"]), found("y"));
        assert_eq!(scan.line("FFFF"), Held::Nothing, "the block ended");

        let mut scan = LineScan::default();
        assert_eq!(long(&mut scan, &["AAAA", "BBBB"], &[]), Held::Nothing);
        assert_eq!(long(&mut scan, &["x", &begin], &[]), Held::Nothing);
        assert_eq!(scan.line("AAAA"), key(), "a block begins");
    }

    /// What a key's block holds of a long line of `pieces`, after the lines `before`, and of the
    /// line `next` after it.
    fn in_block(before: &[&str], pieces: &[&str], next: &str) -> (Held, Held) {
        let mut scan = LineScan::default();
        scan.line(&key_begin("OPENSSH"));
        for line in before {
            scan.line(line);
        }
        let held = long(&mut scan, pieces, &[]);
        (held, scan.line(next))
    }

    /// All of a long line in a key's block tells whether it's a header of the key's, which keeps
    /// the block open: one with a name and a value, one whose name is long, and not one of
    /// spaces with text after them.
    #[test]
    fn tells_a_long_header_line_by_all_of_it() {
        let key = || Held::Key;

        let header = in_block(&[], &["Comment: xx", "x x"], "AAAA");
        let long_name = in_block(&[], &["AAAAAA", "AA: v"], "BBBB");
        let spaces = in_block(&["AAAA"], &["      ", "  x y"], "BBBB");

        assert_eq!(header, (Held::Nothing, key()));
        assert_eq!(long_name, (Held::Nothing, key()));
        assert_eq!(spaces, (Held::Nothing, Held::Nothing));
    }

    /// A key reads the same however its lines are written: indented, as the pull request lists a
    /// commit's message, with white space after them that `git commit` strips, on one line as
    /// git joins a message's first paragraph, or with JSON's escaped line breaks.
    #[test]
    fn gives_a_key_the_same_print_however_its_lines_are_written() {
        let key = key_of(&["Ab1", "Cd2", "Ef3"]);
        let print = text_print(&key.join("\n"));
        let indented: Vec<String> = key.iter().map(|line| format!("  {line}")).collect();
        let trailing: Vec<String> = key.iter().map(|line| format!("{line}   ")).collect();

        assert_eq!(text_print(&indented.join("\n")), print);
        assert_eq!(text_print(&trailing.join("\n")), print);
        assert_eq!(text_print(&key.join(" ")), print);
        assert_eq!(text_print(&format!("\"{}\\n\"", key.join("\\n"))), print);
    }

    /// The data of a long line in a key's block, read a piece at a time, reaches the key's print,
    /// as a scan of the line whole gives it: keys that differ only there differ.
    #[test]
    fn takes_a_long_data_line_into_its_keys_print() {
        let print = |pieces: &[&str]| {
            let mut scan = LineScan::default();
            scan.line(&key_begin("OPENSSH"));
            assert_eq!(long(&mut scan, pieces, &[]), Held::Key);
            scan.line(&key_end("OPENSSH"));
            let prints: Vec<Fingerprint> =
                scan.finish().into_iter().map(|(_, print)| print).collect();
            prints
        };
        let whole = |line: &str| {
            let text = format!("{}\n{line}\n{}", key_begin("OPENSSH"), key_end("OPENSSH"));
            text_print(&text)
        };

        assert_eq!(print(&["AAAA", "BBBB"]), [whole("AAAABBBB")]);
        assert_ne!(print(&["AAAA", "BBBB"]), print(&["AAAA", "CCCC"]));
    }

    /// A print whose slot no key has means the reader lost count of its secrets, which a debug
    /// build stops on rather than give a key the wrong print.
    #[test]
    #[should_panic(expected = "every print has a key's slot")]
    fn stops_on_a_print_whose_slot_no_key_has() {
        let mut secrets = vec![Secret::key()];
        let print = Key::for_run().of(b"key");
        give_prints(&mut secrets, vec![(0, print), (3, print)]);
    }
}
