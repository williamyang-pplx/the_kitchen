//! GitHub-style comment cards, after Primer's `CommentCard`: the HTML
//! drawn around a comment's rendered Markdown. A card has a header (the
//! author's picture, bold name, verb, relative time, labels, a smiley
//! button that opens the reaction picker), the body, and the reactions as
//! pills, each its emoji. The PR's Comments page draws
//! one card per entry beside a timeline rail (reviews as a badge on it);
//! an inline review thread is one card with a row per comment. Clicks come
//! back as `kitchen:` links (see [`link`]). Styles: `web/shot.rs` (`kc-`).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::plugins::conversation::{Choice, Entry, Review};
use crate::plugins::decor::{Author, Comment, Label, Post, Reaction, Tone};
use crate::web::avatars;
use crate::web::html::escape;

/// The rail's x in a Comments page row (points from the row's text start),
/// drawn by the code view under the cards (`Card::rail`).
pub const RAIL_X: f32 = 56.0;

/// The HTML around one rendered body.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Card {
    pub before: String,
    pub after: String,
    /// The row sits on the Comments page's timeline: the code view draws the rail.
    pub rail: bool,
}

/// One post of an inline thread card: its HTML around its Markdown.
#[derive(Debug, Clone, PartialEq, Default, Hash)]
pub struct CardPart {
    pub before: String,
    pub markdown: String,
    pub after: String,
}

/// What a card's link asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum CardLink {
    /// The smiley: open (or close) the reaction picker on this post.
    Picker(String),
    /// A pill or a picker choice: add or remove your reaction `key`.
    React { target: String, key: String, add: bool },
    /// A collapsed thread's header: show or hide the thread with this id.
    Thread(String),
}

/// What the viewer shows open on cards.
#[derive(Debug, Clone, Copy, Default)]
pub struct Open<'a> {
    /// The post (its `react` id) whose picker is open.
    pub picker: Option<&'a str>,
    /// The reactions the picker offers.
    pub choices: &'a [Choice],
}

/// A Comments page entry's card. `clip`: a long entry not expanded (its
/// body is cut off with a "Show all" line under it).
pub fn entry(e: &Entry, clip: bool, open: Open, now: SystemTime) -> Card {
    let p = &e.post;
    let Some(author) = &p.author else { return Card::default() };
    let clip_class = if clip { " kc-clip" } else { "" };
    let more = if clip { "<div class=\"kc-more\"><span class=\"kc-btn\">Show all</span> ⏎</div>" } else { "" };
    let foot = reactions(p, open);
    if let Some(r) = e.review {
        let (class, icon) = match r {
            Review::Approved => ("kc-approved", "✓"),
            Review::ChangesRequested => ("kc-changes", "±"),
            Review::Commented | Review::Dismissed => ("kc-reviewed", "●"),
        };
        let before = format!(
            "<div class=\"kc-entry kc-review\"><div class=\"kc-badge {class}\">{icon}</div><div class=\"kc-event\">{} <b>{}</b> <span class=\"kc-muted\">{}{}</span><span class=\"kc-sp\"></span>{}{}</div><div class=\"kc-card kc-sub\"><div class=\"kc-body{clip_class}\">",
            avatar(author, 20),
            escape(&author.name),
            escape(p.verb.as_deref().unwrap_or("reviewed")),
            when(p, now, " · "),
            labels(&p.labels),
            smiley(p),
        );
        return Card { before, after: format!("</div>{more}{foot}</div></div>"), rail: true };
    }
    let before = format!(
        "<div class=\"kc-entry\"><div class=\"kc-gutter\">{}</div><div class=\"kc-card kc-caret\"><div class=\"kc-head\">{}<span class=\"kc-sp\"></span>{}</div><div class=\"kc-body{clip_class}\">",
        avatar(author, 40),
        name_line(author, p, now, " "),
        labels(&p.labels) + &smiley(p),
    );
    Card { before, after: format!("</div>{more}{foot}</div></div>"), rail: true }
}

/// An inline review thread `c` (with a card: `c.post.author`) as one card:
/// its heading and tags, then a row per post, then a reply hint. A
/// `collapsed` thread (with an id) has its heading as a link that toggles
/// it, and is that heading alone unless `expanded` holds its id. None
/// without an author (the plain drawing stays).
pub fn thread(c: &Comment, expanded: &HashSet<String>, open: Open, now: SystemTime) -> Option<Vec<CardPart>> {
    let author = c.post.author.as_ref()?;
    let n = 1 + c.replies.len();
    let toggle = c.id.as_deref().filter(|_| c.collapsed);
    let collapsed = toggle.is_some_and(|id| !expanded.contains(id));
    let faded = if c.dim || collapsed { " kc-faded" } else { "" };
    let inner = format!(
        "{}<span>{}</span>{}<span class=\"kc-sp\"></span><span>{n} comment{}</span>",
        labels(&c.tags),
        escape(c.heading.as_deref().unwrap_or("")),
        if collapsed { format!("{}<b>{}</b>", avatar(author, 20), escape(&author.name)) } else { String::new() },
        if n == 1 { "" } else { "s" },
    );
    let head = match toggle {
        Some(id) => format!(
            "<div class=\"kc-thread{faded}{}\"><a class=\"kc-thead\" href=\"kitchen:thread/{}\"><span>{}</span>{inner}</a>",
            if collapsed { " kc-collapsed" } else { "" },
            escape_id(id),
            if collapsed { "▸" } else { "▾" },
        ),
        None => format!("<div class=\"kc-thread{faded}\"><div class=\"kc-thead\">{inner}</div>"),
    };
    if collapsed {
        return Some(vec![CardPart { before: head, markdown: String::new(), after: "</div>".into() }]);
    }
    let posts = std::iter::once((&c.post, c.body.as_str())).chain(c.replies.iter().map(|r| (&r.post, r.body.as_str())));
    let mut out: Vec<CardPart> = posts
        .map(|(p, body)| {
            let who = p.author.as_ref().map(|a| format!("{}{}", avatar(a, 24), name_line(a, p, now, " · "))).unwrap_or_default();
            CardPart {
                before: format!("<div class=\"kc-post\"><div class=\"kc-phead\">{who}<span class=\"kc-sp\"></span>{}{}</div><div class=\"kc-pbody\">", labels(&p.labels), smiley(p)),
                markdown: body.to_string(),
                after: format!("</div>{}</div>", reactions(p, open)),
            }
        })
        .collect();
    out[0].before.insert_str(0, &head);
    out.last_mut().expect("a thread has a post").after.push_str("<div class=\"kc-tfoot\"><span class=\"kc-reply\">Reply… ⌘M on this line</span></div></div>");
    Some(out)
}

/// What `href` (a link clicked in a card) asks for; None for any other link.
pub fn link(href: &str) -> Option<CardLink> {
    let rest = href.strip_prefix("kitchen:")?;
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        ["pick", target] => Some(CardLink::Picker(unescape_id(target))),
        ["react", verb @ ("add" | "remove"), key, target] => Some(CardLink::React { target: unescape_id(target), key: unescape_id(key), add: *verb == "add" }),
        ["thread", id] => Some(CardLink::Thread(unescape_id(id))),
        _ => None,
    }
}

/// When `at` (RFC 3339) was, relative to `now`, as GitHub says it: "just
/// now", "4 minutes ago", "2 hours ago", "yesterday", "3 days ago", then
/// "Dec 4" (with the year when it isn't this one).
pub fn relative(at: &str, now: SystemTime) -> String {
    let Some(t) = parse_time(at) else { return at.to_string() };
    let now = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let s = (now - t).max(0);
    let plural = |n: i64, unit: &str| if n == 1 { format!("1 {unit} ago") } else { format!("{n} {unit}s ago") };
    match s {
        0..45 => "just now".into(),
        45..2700 => plural(((s + 30) / 60).max(1), "minute"),
        2700..79200 => plural(((s + 1800) / 3600).max(1), "hour"),
        79200..129600 => "yesterday".into(),
        129600..604800 => plural((s + 43200) / 86400, "day"),
        _ => {
            const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
            let (y, m, d) = civil(t.div_euclid(86400));
            let (this_year, _, _) = civil(now.div_euclid(86400));
            if y == this_year { format!("{} {d}", MONTHS[m - 1]) } else { format!("{} {d}, {y}", MONTHS[m - 1]) }
        }
    }
}

// ------------------------------------------------------------ pieces

/// "<b>al</b> [bot] commented 4 minutes ago": the name, a bot label, the verb and time.
fn name_line(a: &Author, p: &Post, now: SystemTime, sep: &str) -> String {
    let bot = if a.bot { "<span class=\"kc-label\">bot</span>" } else { "" };
    let verb = p.verb.as_deref().map(|v| format!(" {}", escape(v))).unwrap_or_default();
    let t = when(p, now, if verb.is_empty() { sep } else { " " });
    format!("<b class=\"kc-name\">{}</b>{bot}<span class=\"kc-muted\">{verb}{t}</span>", escape(&a.name))
}

/// `sep` and the post's relative time, or nothing without one.
fn when(p: &Post, now: SystemTime, sep: &str) -> String {
    p.at.as_deref().map(|at| format!("{sep}{}", escape(&relative(at, now)))).unwrap_or_default()
}

/// `a`'s picture, `px` square (round; rounded square for a bot): the cached
/// picture, else initials on a color picked from the name.
fn avatar(a: &Author, px: u32) -> String {
    let shape = if a.bot { " kc-sq" } else { "" };
    if let Some(src) = a.avatar.as_deref().and_then(avatars::img) {
        return format!("<img class=\"kc-av{shape}\" src=\"{src}\" width=\"{px}\" height=\"{px}\" alt=\"\">");
    }
    const COLORS: [&str; 7] = ["#7aa2f7", "#7dcfff", "#9ece6a", "#e0af68", "#bb9af7", "#ff9e64", "#f7768e"];
    let color = COLORS[a.name.bytes().fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize)) % COLORS.len()];
    let initial: String = a.name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().collect()).unwrap_or_else(|| "?".into());
    format!("<span class=\"kc-av kc-ini{shape}\" style=\"width:{px}px;height:{px}px;font-size:{}px;background:{color}\">{}</span>", px * 9 / 20, escape(&initial))
}

/// Labels as rounded pills, colored by tone.
fn labels(list: &[Label]) -> String {
    list.iter()
        .map(|l| {
            let tone = match l.tone {
                Tone::Default => "",
                Tone::Accent => " kc-accent",
                Tone::Success => " kc-success",
                Tone::Attention => " kc-attention",
                Tone::Danger => " kc-danger",
            };
            format!("<span class=\"kc-label{tone}\">{}</span>", escape(&l.text))
        })
        .collect()
}

/// The smiley that opens the post's reaction picker (none without a `react` id).
fn smiley(p: &Post) -> String {
    let Some(target) = &p.react else { return String::new() };
    format!(
        "<a class=\"kc-smiley\" href=\"kitchen:pick/{}\"><svg width=\"16\" height=\"16\" viewBox=\"0 0 16 16\"><circle cx=\"8\" cy=\"8\" r=\"6.75\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.5\"/><circle cx=\"5.7\" cy=\"6.5\" r=\"1\" fill=\"currentColor\"/><circle cx=\"10.3\" cy=\"6.5\" r=\"1\" fill=\"currentColor\"/><path d=\"M5.2 9.6c.7 1 1.7 1.5 2.8 1.5s2.1-.5 2.8-1.5\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.4\" stroke-linecap=\"round\"/></svg></a>",
        escape_id(target)
    )
}

/// The post's reaction pills, then (when open on it) the picker's row.
fn reactions(p: &Post, open: Open) -> String {
    let mut out = String::new();
    if !p.reactions.is_empty() {
        out.push_str("<div class=\"kc-reacts\">");
        for r in &p.reactions {
            out.push_str(&pill(p.react.as_deref(), r));
        }
        out.push_str("</div>");
    }
    if let (Some(target), Some(at)) = (p.react.as_deref(), open.picker) {
        if target == at && !open.choices.is_empty() {
            out.push_str("<div class=\"kc-picker\">");
            for c in open.choices {
                let mine = p.reactions.iter().any(|r| r.key == c.key && r.mine);
                let verb = if mine { "remove" } else { "add" };
                let class = if mine { " kc-mine" } else { "" };
                out.push_str(&format!("<a class=\"kc-pick{class}\" href=\"kitchen:react/{verb}/{}/{}\">{}</a>", escape_id(&c.key), escape_id(target), escape(&c.emoji)));
            }
            out.push_str("</div>");
        }
    }
    out
}

/// One reaction pill: its emoji, in the accent color when yours. A link that
/// toggles yours when the post takes reactions.
fn pill(target: Option<&str>, r: &Reaction) -> String {
    let class = if r.mine { "kc-pill kc-mine" } else { "kc-pill" };
    let inner = escape(&r.emoji);
    match target {
        Some(t) => format!("<a class=\"{class}\" href=\"kitchen:react/{}/{}/{}\">{inner}</a>", if r.mine { "remove" } else { "add" }, escape_id(&r.key), escape_id(t)),
        None => format!("<span class=\"{class}\">{inner}</span>"),
    }
}

/// `id` safe in a `kitchen:` link path (percent-encoded but for `[A-Za-z0-9_-]`).
fn escape_id(id: &str) -> String {
    id.bytes().map(|b| if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn unescape_id(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match (b[i], s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Seconds since the epoch of "2026-12-04T17:03:11Z" (or with `±hh:mm`).
fn parse_time(at: &str) -> Option<i64> {
    let num = |r: std::ops::Range<usize>| at.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, s) = (num(0..4)?, num(5..7)?, num(8..10)?, num(11..13)?, num(14..16)?, num(17..19)?);
    let days = days_from_civil(y, mo, d);
    let mut t = days * 86400 + h * 3600 + mi * 60 + s;
    let tz = at.get(19..).unwrap_or("").trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    if let (Some(sign @ ('+' | '-')), Some(oh), Some(om)) = (tz.chars().next(), tz.get(1..3).and_then(|v| v.parse::<i64>().ok()), tz.get(4..6).and_then(|v| v.parse::<i64>().ok())) {
        let off = oh * 3600 + om * 60;
        t -= if sign == '+' { off } else { -off };
    }
    Some(t)
}

/// Days since 1970-01-01 of a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// The civil date (year, month, day) of `days` since 1970-01-01.
fn civil(days: i64) -> (i64, usize, i64) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m as usize, d)
}

/// Something that changes when cards must be drawn again: a picture
/// arrived, or a minute passed (relative times).
pub fn stamp(now: SystemTime) -> (u64, u64) {
    (avatars::generation(), now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() / 60))
}

/// Shared parts of a thread for `Block` (cheap to clone).
pub type Thread = Arc<Vec<CardPart>>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(s: &str) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(parse_time(s).unwrap() as u64)
    }

    fn post(name: &str, react: Option<&str>) -> Post {
        Post {
            author: Some(Author { name: name.into(), avatar: None, bot: name.ends_with("[bot]") }),
            at: Some("2026-12-04T12:00:00Z".into()),
            verb: Some("commented".into()),
            labels: vec![Label { text: "Member".into(), tone: Tone::Default }],
            reactions: vec![
                Reaction { emoji: "👍".into(), key: "THUMBS_UP".into(), mine: true },
                Reaction { emoji: "👀".into(), key: "EYES".into(), mine: false },
            ],
            react: react.map(str::to_string),
            url: None,
        }
    }

    #[test]
    fn times_read_like_github() {
        let now = at("2026-12-04T12:00:00Z");
        let r = |t: &str| relative(t, now);
        assert_eq!(r("2026-12-04T11:59:40Z"), "just now");
        assert_eq!(r("2026-12-04T11:59:00Z"), "1 minute ago");
        assert_eq!(r("2026-12-04T11:56:00Z"), "4 minutes ago");
        assert_eq!(r("2026-12-04T10:00:00Z"), "2 hours ago");
        assert_eq!(r("2026-12-03T10:00:00Z"), "yesterday");
        assert_eq!(r("2026-12-01T12:00:00Z"), "3 days ago");
        assert_eq!(r("2026-11-04T12:00:00Z"), "Nov 4");
        assert_eq!(r("2025-11-04T12:00:00Z"), "Nov 4, 2025");
        assert_eq!(r("2026-12-04T13:00:00+02:00"), "1 hour ago", "an offset counts");
        assert_eq!(r("soon"), "soon", "not a time: as it is");
    }

    #[test]
    fn an_entry_card_has_its_header_body_wrapper_and_reactions() {
        let now = at("2026-12-04T12:04:00Z");
        let e = Entry { id: "c1".into(), body: "lgtm".into(), post: post("al<x>", Some("IC_1=")), ..Default::default() };
        let c = entry(&e, false, Open::default(), now);
        assert!(c.rail);
        assert!(c.before.contains("<b class=\"kc-name\">al&lt;x&gt;</b>"), "the name, escaped: {}", c.before);
        assert!(c.before.contains("commented 4 minutes ago") && c.before.contains("kc-label\">Member<"));
        assert!(c.before.contains("kc-ini") && c.before.ends_with("<div class=\"kc-body\">"), "initials without a picture");
        assert!(c.before.contains("href=\"kitchen:pick/IC_1%3D\""), "the smiley, its id escaped");
        assert!(c.after.contains("class=\"kc-pill kc-mine\" href=\"kitchen:react/remove/THUMBS_UP/IC_1%3D\""), "{}", c.after);
        assert!(c.after.contains("<a class=\"kc-pill\" href=\"kitchen:react/add/EYES/IC_1%3D\">👀</a>"), "a pill is its emoji alone: {}", c.after);
        assert!(!c.after.contains("kc-picker"), "the picker is closed");

        let clipped = entry(&e, true, Open::default(), now);
        assert!(clipped.before.ends_with("<div class=\"kc-body kc-clip\">") && clipped.after.contains("Show all"));

        let choices = [Choice { emoji: "👍".into(), key: "THUMBS_UP".into() }, Choice { emoji: "🎉".into(), key: "HOORAY".into() }];
        let open = entry(&e, false, Open { picker: Some("IC_1="), choices: &choices }, now);
        assert!(open.after.contains("kc-pick kc-mine\" href=\"kitchen:react/remove/THUMBS_UP/IC_1%3D\""));
        assert!(open.after.contains("<a class=\"kc-pick\" href=\"kitchen:react/add/HOORAY/IC_1%3D\">🎉</a>"));

        let plain = Entry { id: "x".into(), title: "@al".into(), body: "hi".into(), ..Default::default() };
        assert_eq!(entry(&plain, false, Open::default(), now), Card::default(), "no author: no card");
    }

    #[test]
    fn a_review_is_a_badge_and_its_body() {
        let mut p = post("bo", None);
        p.verb = Some("approved these changes".into());
        let e = Entry { id: "r1".into(), body: "one nit".into(), post: p, review: Some(Review::Approved), ..Default::default() };
        let c = entry(&e, false, Open::default(), at("2026-12-04T13:00:00Z"));
        assert!(c.before.contains("kc-badge kc-approved") && c.before.contains("approved these changes · 1 hour ago"), "{}", c.before);
        assert!(!c.before.contains("kitchen:pick"), "no react id: no smiley");
        assert!(c.after.contains("<span class=\"kc-pill kc-mine\">"), "pills without a link");
    }

    #[test]
    fn a_thread_is_one_card_with_a_row_per_post() {
        let c = Comment {
            id: Some("9".into()),
            line: Some(41),
            side: Default::default(),
            title: String::new(),
            body: "back off?".into(),
            dim: true,
            replies: vec![crate::plugins::decor::Reply { title: String::new(), body: "done".into(), post: post("me", Some("RC_2")) }],
            repo: None,
            post: post("al", Some("RC_1")),
            heading: Some("Comment on lines +40 to +41".into()),
            tags: vec![Label { text: "Outdated".into(), tone: Tone::Attention }],
            collapsed: false,
            resolved: None,
        };
        let parts = thread(&c, &HashSet::new(), Open::default(), at("2026-12-04T12:00:00Z")).unwrap();
        assert_eq!(parts.iter().map(|p| p.markdown.as_str()).collect::<Vec<_>>(), ["back off?", "done"]);
        assert!(parts[0].before.starts_with("<div class=\"kc-thread kc-faded\">") && parts[0].before.contains("kc-attention\">Outdated<"));
        assert!(parts[0].before.contains("Comment on lines +40 to +41") && parts[0].before.contains("2 comments"));
        assert!(parts[1].before.contains("kitchen:pick/RC_2") && parts[1].after.ends_with("</div></div>"));
        assert!(parts[1].after.contains("Reply…"), "the reply hint closes the card");
        assert!(!parts[0].before.contains("kitchen:thread"), "not collapsed: no toggle");
        let mut plain = c.clone();
        plain.post.author = None;
        assert!(thread(&plain, &HashSet::new(), Open::default(), SystemTime::now()).is_none());

        // Collapsed: its header alone, a link that shows it in full.
        let c = Comment { collapsed: true, ..c };
        let parts = thread(&c, &HashSet::new(), Open::default(), SystemTime::now()).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].markdown, "");
        let head = &parts[0].before;
        assert!(head.starts_with("<div class=\"kc-thread kc-faded kc-collapsed\"><a class=\"kc-thead\" href=\"kitchen:thread/9\"><span>▸</span>"), "{head}");
        assert!(head.contains("<b>al</b>") && head.contains("2 comments") && !parts[0].after.contains("Reply…"));
        let shown = thread(&c, &HashSet::from(["9".to_string()]), Open::default(), SystemTime::now()).unwrap();
        assert_eq!(shown.len(), 2);
        assert!(shown[0].before.contains("href=\"kitchen:thread/9\"><span>▾</span>") && !shown[0].before.contains("kc-collapsed"));
        assert!(shown[1].after.contains("Reply…"));
        // Without an id there is nothing to toggle it by: drawn in full.
        let parts = thread(&Comment { id: None, ..c }, &HashSet::new(), Open::default(), SystemTime::now()).unwrap();
        assert!(parts.len() == 2 && !parts[0].before.contains("kitchen:thread"));
    }

    #[test]
    fn card_links_round_trip() {
        assert_eq!(link("kitchen:pick/IC_1%3D"), Some(CardLink::Picker("IC_1=".into())));
        assert_eq!(link("kitchen:react/add/EYES/IC_1%3D"), Some(CardLink::React { target: "IC_1=".into(), key: "EYES".into(), add: true }));
        assert_eq!(link("kitchen:react/remove/HEART/x"), Some(CardLink::React { target: "x".into(), key: "HEART".into(), add: false }));
        assert_eq!(link("kitchen:thread/9%3D"), Some(CardLink::Thread("9=".into())));
        assert_eq!(link("https://github.com/o/r/pull/1"), None);
        assert_eq!(link("kitchen:react/maybe/HEART/x"), None);
    }
}
