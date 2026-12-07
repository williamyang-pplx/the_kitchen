//! What plugins put on a PR's Comments page (`kitchen.conversation.set`):
//! the PR thread's entries and the comment box's suggestions, per PR view and
//! plugin. Shaped like [`super::dashboard::DashboardStore`]: the UI reads
//! `Arc` snapshots, a new one whenever a plugin sets or clears its part.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::decor::Post;
use super::lock;

/// The viewer a conversation belongs to: the PR's worktree on its host.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize, Serialize)]
pub struct PrView {
    /// `local` or the devbox ssh alias.
    pub host: String,
    pub worktree: String,
}

/// One timeline entry: a comment, a review summary, or a pending post.
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
pub struct Entry {
    /// The plugin's id; the viewer's cursor sticks to it across refreshes.
    pub id: String,
    /// Markdown header line, e.g. "@al · approved · 2026-12-04 11:40"
    /// (unused once `post.author` is set).
    #[serde(default)]
    pub title: String,
    /// GitHub-flavored Markdown.
    #[serde(default)]
    pub body: String,
    /// Its card: author, time, labels, reactions.
    #[serde(flatten)]
    pub post: Post,
    /// A review summary: drawn as a badge on the timeline with its verb.
    #[serde(default)]
    pub review: Option<Review>,
}

/// A review's verdict, the badge it gets on the timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Review {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
}

/// A reaction the picker offers (`kitchen.reactions`).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Choice {
    pub emoji: String,
    /// Handed back in `react` ("THUMBS_UP").
    pub key: String,
}

/// A completion the Comments page's comment box offers.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Suggestion {
    /// What the box is filled with, e.g. "atlantis apply -p infra-prod".
    pub text: String,
    /// Dimmed beside it, e.g. "planned 12:05 · +1 ~2 −0".
    #[serde(default)]
    pub detail: String,
    /// Done already (applied, no changes): drawn faded.
    #[serde(default)]
    pub dim: bool,
}

/// What `kitchen.conversation.set` gives one PR view.
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
pub struct Conversation {
    #[serde(default, deserialize_with = "super::decor::list_or_empty_table")]
    pub entries: Vec<Entry>,
    #[serde(default, deserialize_with = "super::decor::list_or_empty_table")]
    pub suggestions: Vec<Suggestion>,
    /// `owner/repo` that `#12`, `@al` and SHAs in the entries link to.
    #[serde(default)]
    pub repo: Option<String>,
}

/// One view's parts by plugin, in the order plugins first set them, and
/// their merge (what the UI reads).
#[derive(Default)]
struct Parts {
    by_plugin: Vec<(String, Conversation)>,
    merged: Arc<Conversation>,
}

impl Parts {
    fn merge(&mut self) {
        let mut m = Conversation::default();
        for (_, c) in &self.by_plugin {
            m.entries.extend(c.entries.iter().cloned());
            m.suggestions.extend(c.suggestions.iter().cloned());
            m.repo = m.repo.or_else(|| c.repo.clone());
        }
        self.merged = Arc::new(m);
    }
}

#[derive(Default)]
pub struct ConversationStore {
    by_view: Mutex<HashMap<PrView, Parts>>,
    /// The reactions a card's picker offers, by plugin (`kitchen.reactions`).
    choices: Mutex<Vec<(String, Arc<Vec<Choice>>)>>,
    /// Views whose Comments page is on screen (set by the UI).
    showing: Mutex<BTreeSet<PrView>>,
}

impl ConversationStore {
    /// Replace `plugin`'s part of `view`'s conversation.
    pub fn set(&self, plugin: &str, view: PrView, c: Conversation) {
        let mut by_view = lock(&self.by_view);
        let parts = by_view.entry(view).or_default();
        match parts.by_plugin.iter_mut().find(|(p, _)| p == plugin) {
            Some((_, old)) => *old = c,
            None => parts.by_plugin.push((plugin.to_string(), c)),
        }
        parts.merge();
    }

    /// Replace `plugin`'s reaction choices.
    pub fn set_choices(&self, plugin: &str, list: Vec<Choice>) {
        let mut choices = lock(&self.choices);
        choices.retain(|(p, _)| p != plugin);
        choices.push((plugin.to_string(), Arc::new(list)));
    }

    /// The choices of the plugin that set them last (empty: no picker).
    pub fn choices(&self) -> Arc<Vec<Choice>> {
        lock(&self.choices).last().map(|(_, c)| c.clone()).unwrap_or_default()
    }

    /// The plugin unloaded: drop its part of every conversation.
    pub fn clear_owner(&self, plugin: &str) {
        lock(&self.choices).retain(|(p, _)| p != plugin);
        let mut by_view = lock(&self.by_view);
        for parts in by_view.values_mut() {
            if parts.by_plugin.iter().any(|(p, _)| p == plugin) {
                parts.by_plugin.retain(|(p, _)| p != plugin);
                parts.merge();
            }
        }
        by_view.retain(|_, p| !p.by_plugin.is_empty());
    }

    pub fn get(&self, view: &PrView) -> Option<Arc<Conversation>> {
        lock(&self.by_view).get(view).map(|p| p.merged.clone())
    }

    /// Mark `view`'s Comments page shown or hidden; true when that changed.
    pub fn set_showing(&self, view: &PrView, on: bool) -> bool {
        let mut showing = lock(&self.showing);
        if on { showing.insert(view.clone()) } else { showing.remove(view) }
    }

    pub fn showing(&self) -> Vec<PrView> {
        lock(&self.showing).iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(w: &str) -> PrView {
        PrView { host: "local".into(), worktree: w.into() }
    }

    fn conv(id: &str, suggest: &str) -> Conversation {
        Conversation {
            entries: vec![Entry { id: id.into(), title: "@al".into(), body: "hi".into(), ..Default::default() }],
            suggestions: vec![Suggestion { text: suggest.into(), detail: String::new(), dim: false }],
            repo: Some("o/r".into()),
        }
    }

    #[test]
    fn conversations_per_plugin_and_view() {
        let s = ConversationStore::default();
        s.set("github", view("a"), conv("1", "atlantis plan"));
        s.set("notes", view("a"), conv("n", "note"));
        s.set("github", view("a"), conv("2", "atlantis apply"));
        s.set("github", view("b"), conv("3", "x"));
        let a = s.get(&view("a")).unwrap();
        assert_eq!(a.entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["2", "n"], "replaced in place, plugins in first-set order");
        assert_eq!(a.suggestions.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), ["atlantis apply", "note"]);
        assert!(Arc::ptr_eq(&a, &s.get(&view("a")).unwrap()), "the same snapshot until a set");
        s.clear_owner("github");
        assert_eq!(s.get(&view("a")).unwrap().entries.len(), 1);
        assert!(s.get(&view("b")).is_none());
        assert!(s.set_showing(&view("a"), true) && !s.set_showing(&view("a"), true));
        assert_eq!(s.showing(), [view("a")]);
        assert!(s.set_showing(&view("a"), false));
        assert!(s.showing().is_empty());

        s.set_choices("github", vec![Choice { emoji: "👍".into(), key: "THUMBS_UP".into() }]);
        assert_eq!(s.choices()[0].key, "THUMBS_UP");
        s.clear_owner("github");
        assert!(s.choices().is_empty(), "cleared on unload");
    }

    /// An entry with a card's fields, as the github plugin sends it; one
    /// without them still parses.
    #[test]
    fn entries_parse_with_and_without_a_card() {
        let e: Entry = serde_json::from_value(serde_json::json!({
            "id": "c1", "body": "lgtm", "at": "2026-12-04T12:03:00Z", "verb": "commented", "react": "IC_1",
            "author": { "name": "al", "avatar": "https://x/al.png" },
            "labels": [{ "text": "Member" }, { "text": "plan ready", "tone": "success" }],
            "reactions": [{ "emoji": "👍", "key": "THUMBS_UP", "count": 2, "mine": true, "who": {} }],
            "review": "changes_requested",
        }))
        .unwrap();
        assert_eq!(e.post.author.as_ref().unwrap().name, "al");
        assert_eq!(e.post.labels[1].tone, crate::plugins::decor::Tone::Success);
        assert!(e.post.reactions[0].mine && e.post.reactions[0].who.is_empty(), "an empty Lua table is no one");
        assert_eq!((e.review, e.post.react.as_deref()), (Some(Review::ChangesRequested), Some("IC_1")));
        let old: Entry = serde_json::from_value(serde_json::json!({ "id": "c2", "title": "@al", "body": "hi" })).unwrap();
        assert!(old.post.author.is_none() && old.review.is_none());
    }
}
