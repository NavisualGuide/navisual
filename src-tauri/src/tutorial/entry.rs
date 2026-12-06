//! Whether an address the user typed is read as a tutorial, and whether they are asked first.
//!
//! Decided by the founder 2026-12-05 (plan 3.5): a few known tutorial sites are read without
//! asking; any other public address is read only after the user says it is a tutorial; an
//! address on the user's own network is never read. Opening a link is not always harmless: a
//! one-time sign-in or password-reset link is spent by our visit, a "confirm" or "unsubscribe"
//! link acts on the user's behalf, and a key in the address would travel with the page to the AI.
//! So anything carrying a query string is asked about too, even on a known site.
//!
//! The list is a trust decision, not a behavioural workaround (rule 16): it names sites whose
//! pages are instructions, and adding one is one line.

use std::net::IpAddr;
use std::sync::OnceLock;

use regex::Regex;

/// Sites whose pages are read without asking, when the address has no query string. The ones
/// measured readable on 2026-12-05 (plan appendix A), plus our own guides.
pub const TUTORIAL_SITES: &[&str] = &[
    "wikihow.com",
    "howtogeek.com",
    "support.microsoft.com",
    "learn.microsoft.com",
    "w3schools.com",
    "runoob.com",
    "sspai.com",
    "jingyan.baidu.com",
    "navisualguide.com",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// A known tutorial site: read it.
    Read,
    /// Ask the user whether this page is a tutorial to follow before reading it.
    Ask,
    /// Never read: the address is somewhere to go, not something to follow.
    Skip(SkipReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The user's own network or machine: a router or printer page, an intranet name.
    LocalNetwork,
    /// An installer or archive: something to download, not instructions.
    FileDownload,
    /// A document file (PDF, Word, PowerPoint): read by the file converters, not this reader.
    Document,
}

/// Every http(s) address in the text, in order, trailing sentence punctuation dropped.
pub fn find_urls(text: &str) -> Vec<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| Regex::new(r#"https?://[^\s<>"'，。、；：！？）)\]】」]+"#).expect("static regex"));
    r.find_iter(text)
        .filter_map(|m| {
            let u = m.as_str().trim_end_matches(['.', ',', ';', ':', '!', '?']);
            url::Url::parse(u).ok().map(|_| u.to_string())
        })
        .collect()
}

pub fn classify(address: &str) -> Entry {
    let Ok(u) = url::Url::parse(address) else {
        return Entry::Skip(SkipReason::LocalNetwork);
    };
    let Some(host) = u.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase()) else {
        return Entry::Skip(SkipReason::LocalNetwork);
    };
    if is_local_host(&host) {
        return Entry::Skip(SkipReason::LocalNetwork);
    }
    let path = u.path().to_ascii_lowercase();
    let ext = path.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if !path.ends_with('/') && FILE_EXTS.contains(&ext) {
        return Entry::Skip(SkipReason::FileDownload);
    }
    if !path.ends_with('/') && DOC_EXTS.contains(&ext) {
        return Entry::Skip(SkipReason::Document);
    }
    let known = TUTORIAL_SITES.iter().any(|s| host == *s || host.ends_with(&format!(".{s}")));
    let plain = u.query().is_none_or(str::is_empty) && u.username().is_empty() && u.password().is_none();
    if known && plain {
        Entry::Read
    } else {
        Entry::Ask
    }
}

const FILE_EXTS: &[&str] = &[
    "exe", "msi", "msix", "msixbundle", "appx", "appxbundle", "zip", "rar", "7z", "tar", "gz", "tgz",
    "bz2", "xz", "iso", "img", "dmg", "pkg", "apk", "cab", "jar", "deb", "rpm", "bin", "bat", "cmd",
    "ps1", "vbs", "reg", "scr",
];
const DOC_EXTS: &[&str] = &["pdf", "doc", "docx", "ppt", "pptx", "xls", "xlsx", "odt", "odp", "ods", "rtf", "epub"];

/// Loopback, private and link-local addresses, `.local`/`.lan`/`.home.arpa`/`.internal` names,
/// and single-label names (`http://router/`, `http://intranet/`), which only resolve inside a
/// network.
fn is_local_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified(),
            IpAddr::V6(v6) => {
                let first = v6.segments()[0];
                v6.is_loopback() || v6.is_unspecified() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
            }
        };
    }
    host == "localhost"
        || !host.contains('.')
        || [".localhost", ".local", ".lan", ".home.arpa", ".internal", ".intranet", ".corp"]
            .iter()
            .any(|s| host.ends_with(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_every_address_and_drops_sentence_punctuation() {
        assert_eq!(
            find_urls("按这个教程带我做：https://navisualguide.com/guides/x/。再看 https://a.com/b.html."),
            vec!["https://navisualguide.com/guides/x/", "https://a.com/b.html"]
        );
        assert_eq!(find_urls("（https://a.com/x）"), vec!["https://a.com/x"]);
        assert!(find_urls("no address here").is_empty());
    }

    #[test]
    fn known_tutorial_sites_are_read_without_asking() {
        for u in [
            "https://www.wikihow.com/Take-a-Screenshot-in-Microsoft-Windows",
            "https://support.microsoft.com/zh-cn/powerpoint/change-the-size-of-your-powerpoint-slides",
            "https://jingyan.baidu.com/article/ea24bc39e3aa959b63b3311c.html",
            "https://navisualguide.com/guides/orcaslicer-connect-printer-wifi/",
        ] {
            assert_eq!(classify(u), Entry::Read, "{u}");
        }
    }

    #[test]
    fn other_sites_and_anything_with_a_query_are_asked_about() {
        for u in [
            "https://www.alphr.com/how-to-flip-an-image-in-gimp",
            "https://github.com/login",
            // a known site, but the query could be a one-time token
            "https://learn.microsoft.com/en-us/windows/wsl/install?tabs=x&token=abc",
            "https://example.com/verify?token=abc123",
            // a look-alike is not the known site
            "https://wikihow.com.example.net/guide",
            "https://user:pw@support.microsoft.com/x",
        ] {
            assert_eq!(classify(u), Entry::Ask, "{u}");
        }
    }

    #[test]
    fn the_users_own_network_is_never_read() {
        for u in [
            "http://192.168.1.1",
            "http://10.0.0.5:4408/",
            "http://172.20.3.4/admin",
            "http://127.0.0.1:8080/",
            "http://localhost:1420/",
            "http://[::1]/",
            "http://[fd12::1]/",
            "http://printer.local/",
            "http://router/",
        ] {
            assert_eq!(classify(u), Entry::Skip(SkipReason::LocalNetwork), "{u}");
        }
        assert_eq!(classify("http://172.32.0.1/"), Entry::Ask, "172.32 is public");
    }

    #[test]
    fn installers_and_documents_are_not_read_as_pages() {
        assert_eq!(
            classify("https://www.python.org/ftp/python/3.13.1/python-3.13.1-amd64.exe"),
            Entry::Skip(SkipReason::FileDownload)
        );
        assert_eq!(classify("https://example.com/a/setup.ZIP"), Entry::Skip(SkipReason::FileDownload));
        assert_eq!(classify("https://example.com/manual.pdf"), Entry::Skip(SkipReason::Document));
        // a page whose path merely mentions an extension is still a page
        assert_eq!(classify("https://www.howtogeek.com/how-to-open-a-zip/"), Entry::Read);
    }
}
