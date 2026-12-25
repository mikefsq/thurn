//! One recovery copy per open composer. A late write after close must remove
//! its own copy, while an edit during a queued send must be checkpointed again.
use super::*;
use crate::{Paths, jobs, send::EditorCopy};

const INTERVAL: Duration = Duration::from_secs(5);

type WriteResult = Result<(EditorCopy, Result<(), String>), String>;
#[derive(Default)]
pub struct Autosave {
    pub changed: Cell<bool>,
    copy: RefCell<Option<EditorCopy>>,
    writing: Cell<bool>,
    closed: Cell<bool>,
}

/// Both desktop clients supply only a weak handle and the editor-specific snapshot.
pub fn schedule<T: 'static>(
    editor: std::rc::Weak<T>,
    recovery: fn(&T) -> &Autosave,
    editing: fn(&T) -> bool,
    checkpoint: fn(&Rc<T>, bool),
) {
    runtime::spawn(async move {
        loop {
            runtime::sleep(INTERVAL).await;
            let Some(editor) = editor.upgrade() else { break };
            let state = recovery(&editor);
            if state.closed() { break; }
            if editing(&editor) && state.changed.get() { checkpoint(&editor, false); }
        }
    });
}

impl Autosave {
    pub fn closed(&self) -> bool {
        self.closed.get()
    }
    pub fn writing(&self) -> bool {
        self.writing.get()
    }
    pub fn has_copy(&self) -> bool {
        self.copy.borrow().is_some()
    }
    pub fn restore(&self, copy: EditorCopy) {
        self.copy.replace(Some(copy));
        self.changed.set(false);
    }

    pub fn checkpoint(
        self: &Rc<Self>,
        paths: Paths,
        force: bool,
        modified: impl FnOnce() -> bool,
        snapshot: impl FnOnce() -> (Draft, [String; 4]),
        finished: impl FnOnce(Result<bool, String>) + 'static,
    ) {
        if self.closed() {
            return;
        }
        if self.writing() {
            return self.changed.set(true);
        }
        self.changed.set(false);
        if !force && !self.has_copy() && !modified() {
            return;
        }
        let (draft, fields) = snapshot();
        let mut copy = self.copy.take().unwrap_or_default();
        self.writing.set(true);
        let autosave = self.clone();
        runtime::spawn(async move {
            let dir = paths.clone();
            let result = jobs::work("recovery", move || {
                let saved = copy.save(&dir, draft, fields).map_err(|e| e.to_string());
                (copy, saved)
            })
            .await;
            finished(autosave.finish(result, &paths));
        });
    }

    /// True means another edit arrived during the previous write.
    fn finish(&self, result: WriteResult, paths: &Paths) -> Result<bool, String> {
        self.writing.set(false);
        let saved = match result {
            Ok((copy, saved)) => {
                self.copy.replace(Some(copy));
                saved
            }
            Err(error) => Err(error),
        };
        if self.closed() {
            self.close(paths)?;
            return Ok(false);
        }
        if let Err(error) = saved {
            self.changed.set(true);
            return Err(format!("Could not save a recovery copy. {error}"));
        }
        Ok(self.changed.get())
    }

    pub fn close(&self, paths: &Paths) -> Result<(), String> {
        self.closed.set(true);
        if let Some(mut copy) = self.copy.take() {
            copy.clear(paths)
                .map_err(|e| format!("Could not remove the recovery copy. {e}"))?;
        }
        Ok(())
    }
}

async fn open(
    mut copy: EditorCopy,
    app: &App,
) -> Result<(EditorCopy, anyhow::Result<(Draft, Option<[String; 4]>)>), String> {
    let (paths, cfg) = (app.paths.clone(), app.cfg());
    jobs::work("recovery", move || {
        let result = copy.open(&paths, &cfg);
        (copy, result)
    })
    .await
}

pub struct Question {
    pub title: &'static str,
    pub detail: String,
    pub buttons: [&'static str; 2],
    pub default: usize,
}

/// Opening a recovery copy never sends it. A failed read keeps the original
/// unless the user explicitly confirms permanent removal in a second prompt.
pub async fn review(
    app: &App,
    active: impl Fn() -> bool,
    ask: impl AsyncFn(Question) -> bool,
    restore: impl Fn(EditorCopy, Draft, Option<[String; 4]>),
) {
    let paths = app.paths.clone();
    let error = |text: &str| app.ui(|ui| ui.status(text, true));
    let copies = match jobs::work("recovery", move || EditorCopy::pending(&paths)).await {
        Ok(Ok(copies)) => copies,
        Ok(Err(e)) => return error(&format!("Cannot check for unsaved messages. {e}")),
        Err(_) => return error("Cannot check for unsaved messages."),
    };
    if copies.is_empty() || !active() || !ask(Question{
        title:"Recover unsaved messages?",
        detail:"Thurn closed with messages still open. Review each one and check Sent before sending again. Nothing will be sent automatically.".into(),
        buttons:["Later","Review Messages"],default:1,
    }).await {return;}
    for copy in copies {
        if !active() {
            return;
        }
        let loaded = open(copy, app).await;
        if !active() {
            return;
        }
        match loaded {
            Ok((copy, Ok((draft, fields)))) => restore(copy, draft, fields),
            Ok((mut copy, Err(e))) => {
                if !ask(Question {
                    title: "Unable to recover a message",
                    detail: format!("{e:#}\n\nKeep this copy to try again at the next launch."),
                    buttons: ["Keep Copy", "Discard Copy…"],
                    default: 0,
                })
                .await
                    || !active()
                {
                    continue;
                }
                if ask(Question{
                    title:"Permanently discard this recovery copy?",
                    detail:"This removes the local unsaved message and its attachments. Saved drafts and sent mail stay in place.".into(),
                    buttons:["Cancel","Discard Copy"],default:0,
                }).await && active(){
                    let paths=app.paths.clone();
                    if !matches!(jobs::work("recovery",move||copy.clear(&paths)).await,Ok(Ok(()))){
                        error("Could not remove the recovery copy.");
                    }
                }
            }
            Err(_) => error("Could not open the recovery copy. It has been kept."),
        }
    }
}

#[test]
fn closing_during_autosave_removes_the_late_copy() -> anyhow::Result<()> {
    let session = crate::headless::Session::new(0)?;
    let paths = &session.app.paths;
    let draft = Draft::new(&session.app.cfg(), "first")?;
    let state = Rc::new(Autosave::default());
    state.checkpoint(
        paths.clone(),
        true,
        || true,
        || (draft, Default::default()),
        |result| assert!(!result.unwrap()),
    );
    assert!(state.writing());
    state.close(paths).map_err(anyhow::Error::msg)?;
    session.wait(|| !state.writing());
    assert!(!state.has_copy());
    assert!(EditorCopy::pending(paths)?.is_empty());
    Ok(())
}

#[test]
fn overlapping_checkpoints_coalesce_and_failed_writes_retry() -> anyhow::Result<()> {
    let session = crate::headless::Session::new(0)?;
    let paths = &session.app.paths;
    let draft = Draft::new(&session.app.cfg(), "first")?;
    let state = Rc::new(Autosave::default());
    state.checkpoint(
        paths.clone(),
        true,
        || true,
        || (draft, Default::default()),
        |result| assert!(result.unwrap()),
    );
    state.checkpoint(
        paths.clone(),
        true,
        || unreachable!(),
        || unreachable!(),
        |_| unreachable!(),
    );
    session.wait(|| !state.writing());
    assert_eq!(EditorCopy::pending(paths)?.len(), 1);
    assert!(state.changed.get());
    state.changed.set(false);
    assert!(state.finish(Err("interrupted".into()), paths).is_err());
    assert!(state.changed.get());
    state.close(paths).map_err(anyhow::Error::msg)?;
    Ok(())
}
