//! How git-agent shows a git command that failed, or another that works with the repository: the
//! command and what it said, with every URL in them shown without the user name and password it may
//! hold, as git itself shows a URL.

use std::borrow::Cow;
use std::process::ExitStatus;

/// What separates a URL's scheme from the rest of it.
const SCHEME_END: &str = "://";

/// What git with `args` failing says: the command, then `said`, git's error or how it ended.
pub(super) fn failure(args: &[&str], said: &[u8]) -> String {
    failure_of("git", args, said)
}

/// Why a command that ended with `status` failed: what it `said`, or how it ended when it said
/// nothing, as one that a signal killed.
pub(crate) fn reason(status: ExitStatus, said: &[u8]) -> Cow<'_, [u8]> {
    if said.trim_ascii().is_empty() {
        Cow::Owned(status.to_string().into_bytes())
    } else {
        Cow::Borrowed(said)
    }
}

/// What another `program` that works with the repository, such as `gh`, says when it fails with
/// `args`, as [`failure`] does.
pub(crate) fn failure_of(program: &str, args: &[&str], said: &[u8]) -> String {
    described(program, args, "failed", said)
}

/// What git with `args` failing in git-agent's temporary worktree says, as [`failure`] does.
pub(super) fn failure_in_worktree(args: &[&str], said: &[u8]) -> String {
    described("git", args, "failed in the temporary worktree", said)
}

fn described(program: &str, args: &[&str], what_happened: &str, said: &[u8]) -> String {
    let args: Vec<String> = args.iter().map(|arg| without_credentials(arg)).collect();
    format!(
        "`{program} {}` {what_happened}: {}",
        args.join(" "),
        text_without_credentials(String::from_utf8_lossy(said).trim())
    )
}

/// `value`, such as one argument or a remote, with the user name and password taken out of each
/// URL in it: the part before the host that ends in `@`, so that `https://…@host/x` shows as
/// `https://host/x`. It goes by the text alone, so that a URL no parser accepts, or one inside a
/// longer word such as `--upload-pack=…` or `helper::https://…`, loses them too. A host ends only
/// at a `/`; git ends it at a `?` or `#` as well, so this takes out all that git reads as a user
/// name and password, and at times more.
pub(crate) fn without_credentials(value: &str) -> String {
    masked(value, |c| c == '/')
}

/// `text`, such as git's error, as [`without_credentials`] shows a value, except that an ASCII
/// blank ends a URL too, as it ends a word. Other blanks don't: git reads a no-break space as part
/// of a password.
fn text_without_credentials(text: &str) -> String {
    masked(text, |c| c == '/' || c.is_ascii_whitespace())
}

/// `text` with each URL's user name and password taken out, its host ending at a character that
/// `ends_host`.
fn masked(text: &str, ends_host: fn(char) -> bool) -> String {
    let mut pieces = text.split(SCHEME_END);
    let before_any_url = pieces.next().unwrap_or_default();
    std::iter::once(before_any_url)
        .chain(pieces.map(|after_scheme| without_user_info(after_scheme, ends_host)))
        .collect::<Vec<_>>()
        .join(SCHEME_END)
}

/// The part of a URL after its scheme, `after_scheme`, without the user name and password before
/// its host: everything up to the last `@` before the host ends. A URL with no `@` there has
/// none, and stays as it is.
fn without_user_info(after_scheme: &str, ends_host: fn(char) -> bool) -> &str {
    let host_end = after_scheme.find(ends_host).unwrap_or(after_scheme.len());
    after_scheme[..host_end]
        .rfind('@')
        .map_or(after_scheme, |at| &after_scheme[at + 1..])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A password built from parts, so that this file holds nothing that looks like one.
    fn password() -> String {
        ["pass", "word", "-", "4096"].concat()
    }

    #[test]
    fn names_the_command_and_what_git_said() {
        assert_eq!(
            failure(&["rev-parse", "--verify", "HEAD"], b"fatal: bad revision\n"),
            "`git rev-parse --verify HEAD` failed: fatal: bad revision"
        );
        assert_eq!(
            failure_in_worktree(&["clean", "-ffdxq"], b" denied \n"),
            "`git clean -ffdxq` failed in the temporary worktree: denied"
        );
        assert_eq!(failure(&["fetch"], b""), "`git fetch` failed: ");
        assert_eq!(
            failure_of("gh", &["pr", "list"], b"not logged in\n"),
            "`gh pr list` failed: not logged in"
        );
    }

    /// A URL among the arguments, and one git repeats in its error, are named without the user
    /// name and password.
    #[test]
    fn names_a_url_without_its_credentials_in_the_command_and_in_what_git_said() {
        let url = ["https://someone:", &password(), "@127.0.0.1:9/x.git"].concat();
        let said = format!("error: No such remote '{url}'\n");
        let shown = failure(&["remote", "get-url", "--", &url], said.as_bytes());
        assert_eq!(
            shown,
            "`git remote get-url -- https://127.0.0.1:9/x.git` failed: \
             error: No such remote 'https://127.0.0.1:9/x.git'"
        );
        let in_worktree = failure_in_worktree(&["fetch", &url], b"");
        assert!(!in_worktree.contains(&password()), "{in_worktree}");
    }

    /// Each form a URL can take loses its user name and password, as a value and in text, whatever a
    /// URL parser makes of it. `CREDS` stands for a user name and password, put together when the
    /// test runs.
    #[test]
    fn takes_the_credentials_out_of_every_url() {
        let cases = [
            ("https://CREDS@h/x.git", "https://h/x.git"),
            ("https://someone@h/x.git", "https://h/x.git"),
            ("HTTPS://CREDS@h", "HTTPS://h"),
            ("ssh://CREDS@h:22/x", "ssh://h:22/x"),
            ("file://CREDS@/srv/x.git", "file:///srv/x.git"),
            ("https://CREDS@[::1]:8080/x", "https://[::1]:8080/x"),
            ("https://CREDS@h:99999/x", "https://h:99999/x"),
            ("https://some\\CREDS@h/x", "https://h/x"),
            ("https://CREDS@h%x/x", "https://h%x/x"),
            ("https://CREDS@CREDS@h/x", "https://h/x"),
            ("https://CREDS@h?x=1", "https://h?x=1"),
            ("https://CREDS@h#top", "https://h#top"),
            (
                "--upload-pack=x https://CREDS@h/x",
                "--upload-pack=x https://h/x",
            ),
            ("--receive-pack=https://CREDS@h", "--receive-pack=https://h"),
            ("helper::https://CREDS@h/x", "helper::https://h/x"),
            ("remote.o.url=https://CREDS@h", "remote.o.url=https://h"),
            ("'https://CREDS@h/x'", "'https://h/x'"),
            ("https://CREDS@a https://CREDS@b/x", "https://a https://b/x"),
            ("x://CREDS@y://CREDS@z", "x://y://z"),
            ("x://@", "x://"),
        ];
        let credentials = ["someone:", &password()].concat();
        for (text, shown) in cases {
            let text = text.replace("CREDS", &credentials);
            assert_eq!(without_credentials(&text), shown, "{text}");
            assert_eq!(text_without_credentials(&text), shown, "{text}");
        }
    }

    /// A password holding a `?`, a `#`, an encoded `@` or a blank that isn't ASCII is taken out
    /// whole, as git reads it whole. In a value, so is one holding an ASCII blank, which in text
    /// ends a word.
    #[test]
    fn takes_out_a_password_whatever_characters_it_holds() {
        let url = |inside: &str| ["https://someone:", &password(), inside, "x@h/x"].concat();
        for inside in ["?", "#", "%40", "\u{a0}", "\u{3000}"] {
            assert_eq!(
                without_credentials(&url(inside)),
                "https://h/x",
                "{inside:?}"
            );
            assert_eq!(
                text_without_credentials(&url(inside)),
                "https://h/x",
                "{inside:?}"
            );
        }
        for blank in [" ", "\t", "\n"] {
            assert_eq!(without_credentials(&url(blank)), "https://h/x", "{blank:?}");
        }
    }

    /// In text, an ASCII blank ends a URL, so an `@` in the next word stays. In a value it doesn't,
    /// and neither does a `?` or `#`: everything up to the last `@` goes, a query or fragment
    /// included, since taking out too much is safer than too little.
    #[test]
    fn ends_a_url_at_a_blank_only_in_text() {
        let words = "https://example.com and someone@example.com";
        assert_eq!(text_without_credentials(words), words);
        assert_eq!(without_credentials(words), "https://example.com");
        for (value, shown) in [
            (
                "https://example.com?to=someone@example.com",
                "https://example.com",
            ),
            ("https://example.com#someone@x", "https://x"),
        ] {
            assert_eq!(without_credentials(value), shown);
            assert_eq!(text_without_credentials(value), shown);
        }
    }

    /// Text with no URL, or a URL with nothing before its host, stays as it is, as a value and in
    /// text, and so does an `@` after a `/`, which git too takes as the end of the host.
    #[test]
    fn keeps_text_without_credentials_as_it_is() {
        for kept in [
            "",
            "HEAD",
            "refs/heads/main",
            "--end-of-options",
            "core.commentChar=#",
            "a:b",
            "git@github.com:someone/x.git",
            "https://github.com/someone/x.git",
            "https://registry.example/@scope/package",
            "https://someone:pa/ss@example.com",
            "https://",
            "://",
            "fatal: unable to access 'https://example.com/x.git/': 403",
            "ünïcödé://hôst/ü@x",
        ] {
            assert_eq!(without_credentials(kept), kept);
            assert_eq!(text_without_credentials(kept), kept);
        }
    }
}
