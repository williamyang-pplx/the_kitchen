//! Test fixtures: a git repo on disk, an engine whose one workspace holds
//! it, and a viewer on it driven frame by frame.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::engine::Engine;
use crate::panels::PanelCtx;
use crate::viewer::Viewer;

/// A git repo in a fresh temp dir, removed on drop.
pub struct TestRepo {
    pub dir: PathBuf,
}

impl TestRepo {
    /// `setup` (sh, run in the repo) makes the files; they become one
    /// commit that `origin/main` points at.
    pub fn new(setup: &str) -> TestRepo {
        TestRepo::create(&[], setup)
    }

    pub fn with_files(files: &[(&str, &str)]) -> TestRepo {
        TestRepo::create(files, "true")
    }

    fn create(files: &[(&str, &str)], setup: &str) -> TestRepo {
        let repo = TestRepo { dir: std::env::temp_dir().join(format!("kt-test-{}", kitchen_core::util::new_id())) };
        std::fs::create_dir_all(&repo.dir).unwrap();
        for (path, text) in files {
            let p = repo.dir.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        repo.sh(&format!(
            "git init -q -b main && git config user.email t@t && git config user.name t && {setup} \
             && git add . && git commit -qm i && git update-ref refs/remotes/origin/main HEAD"
        ));
        repo
    }

    pub fn path(&self) -> String {
        self.dir.display().to_string()
    }

    pub fn sh(&self, sh: &str) {
        assert!(std::process::Command::new("sh").arg("-c").arg(sh).current_dir(&self.dir).status().unwrap().success(), "{sh}");
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Removes the siblings a test's views created beside `repo` (a view's
/// checkout, the spares its refill made) once the refill is done.
pub fn remove_siblings(engine: &Engine, repo: &TestRepo) {
    while engine.refilling_spares() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let prefix = format!("{}-", repo.dir.file_name().unwrap().to_string_lossy());
    for d in std::fs::read_dir(repo.dir.parent().unwrap()).unwrap().flatten() {
        if d.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_dir_all(d.path());
        }
    }
}

/// An engine with one workspace `w` on `host` at `wt`, with a tab per id
/// in `tabs` (all on `wt`).
pub fn engine(host: &str, wt: &str, tabs: &[&str]) -> (egui::Context, Arc<Engine>) {
    engine_with_dirs(host, wt, tabs, Vec::new())
}

fn engine_with_dirs(host: &str, wt: &str, tabs: &[&str], viewer_default_dirs: Vec<String>) -> (egui::Context, Arc<Engine>) {
    use kitchen_core::db::{Db, TabRow, WorkspaceRow};
    let ctx = egui::Context::default();
    crate::theme::install(&ctx);
    let db = Db::open_in_memory().unwrap();
    let ws = WorkspaceRow { id: "w".into(), name: "w".into(), host: host.into(), repo_path: wt.into(), github_slug: None, default_branch: Some("main".into()), position: 0, pinned: false, service: false };
    db.insert_workspace(&ws).unwrap();
    for (i, id) in tabs.iter().enumerate() {
        let tab = TabRow { id: id.to_string(), workspace_id: "w".into(), title: id.to_string(), worktree: wt.into(), branch: None, tmux_session: id.to_string(), position: i as i64, harness: Some("claude".into()), agent_session: None, local_base: None };
        db.insert_tab(&tab).unwrap();
    }
    let settings = crate::settings::Settings { viewer_default_dirs, ..Default::default() };
    let engine = Engine::with_settings(ctx.clone(), db, settings, Default::default()).unwrap();
    (ctx, engine)
}

/// A viewer's surroundings: the engine of a one-tab workspace on `repo`.
pub struct Harness {
    pub ctx: egui::Context,
    pub engine: Arc<Engine>,
    pub repo: TestRepo,
    /// The window size `frame_with` draws at (900×700); a test may shrink it.
    pub screen: std::cell::Cell<egui::Vec2>,
}

impl Harness {
    pub fn new(repo: TestRepo) -> Harness {
        Self::with_dirs(repo, vec![])
    }

    pub fn with_dirs(repo: TestRepo, dirs: Vec<String>) -> Harness {
        let (ctx, engine) = engine_with_dirs("local", &repo.path(), &["t"], dirs);
        Harness { ctx, engine, repo, screen: std::cell::Cell::new(egui::vec2(900.0, 700.0)) }
    }

    /// A viewer on the tab.
    pub fn viewer(&self) -> Viewer {
        let w = self.engine.workspaces()[0].clone();
        Viewer::new(&self.engine, &w, &w.tabs[0])
    }

    /// One frame with `events`; the view a PR menu pick handed the window, if any.
    pub fn frame_with(&self, v: &mut Viewer, events: Vec<egui::Event>) -> Option<crate::engine::View> {
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.screen.get())), events, ..Default::default() };
        let mut picked = None;
        let mut out = self.ctx.run_ui(input, |ui| {
            let mut cx = PanelCtx { engine: &self.engine, focused: true, clicked: false, view: None };
            v.ui(ui, &mut cx);
            picked = cx.view.take();
        });
        out.textures_delta.clear();
        picked
    }

    pub fn frame(&self, v: &mut Viewer) {
        let _ = self.frame_with(v, Vec::new());
    }

    pub fn text(&self, v: &mut Viewer, text: &str) {
        let _ = self.frame_with(v, vec![egui::Event::Text(text.into())]);
    }

    pub fn key(&self, v: &mut Viewer, key: egui::Key) {
        let ev = egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        let _ = self.frame_with(v, vec![ev]);
    }

    /// Frames until `done` (background reads land between them).
    pub fn settle(&self, v: &mut Viewer, done: &dyn Fn(&Viewer) -> bool) {
        for _ in 0..300 {
            self.frame(v);
            if done(v) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("viewer never settled");
    }
}
