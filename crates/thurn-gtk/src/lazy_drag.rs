//! In-process folder drops only ask for the selection string. An external file
//! drop requests URIs, possibly more than once during the same drag.
use futures_util::{FutureExt, future::{LocalBoxFuture, Shared}};
use gtk::{gdk, gio, glib, prelude::*, subclass::prelude::*};
use std::{cell::OnceCell, path::PathBuf};

type Export = Shared<LocalBoxFuture<'static, Result<String, glib::Error>>>;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Files(pub OnceCell<Export>);

    #[glib::object_subclass]
    impl ObjectSubclass for Files {
        const NAME: &'static str = "ThurnDragFiles";
        type Type = super::Files;
        type ParentType = gdk::ContentProvider;
    }
    impl ObjectImpl for Files {}
    impl ContentProviderImpl for Files {
        fn formats(&self) -> gdk::ContentFormats {
            gdk::ContentFormats::new(&["text/uri-list"])
        }

        fn write_mime_type_future(&self, mime: &str, stream: &gio::OutputStream, priority: glib::Priority)
            -> LocalBoxFuture<'static, Result<(), glib::Error>>
        {
            if mime != "text/uri-list" { return self.parent_write_mime_type_future(mime, stream, priority); }
            let export = self.0.get().unwrap().clone();
            let stream = stream.clone();
            Box::pin(async move {
                let (_, _, error) = stream.write_all_future(export.await?.into_bytes(), priority)
                    .await.map_err(|(_, error)| error)?;
                error.map_or(Ok(()), Err)
            })
        }
    }
}

glib::wrapper! {
    pub struct Files(ObjectSubclass<imp::Files>) @extends gdk::ContentProvider;
}

pub(super) fn provider(gui: &crate::Gui, export: impl FnOnce() -> anyhow::Result<Vec<PathBuf>> + Send + 'static) -> gdk::ContentProvider {
    let files: Files = glib::Object::new();
    let weak = gui.weak.clone();
    let job = async move {
        let paths = gio::spawn_blocking(move || crate::profile::timed("gtk_drag_export", export)).await.unwrap_or_else(|_| Err(anyhow::anyhow!("Export interrupted")))
            .map_err(|e| {
                if let Some(gui) = weak.upgrade() { gui.set_status(&format!("{e:#}"), true); }
                glib::Error::new(gio::IOErrorEnum::Failed, &format!("{e:#}"))
            })?;
        Ok(paths.iter().map(|p| format!("{}\r\n", gio::File::for_path(p).uri())).collect())
    };
    files.imp().0.set(job.boxed_local().shared()).ok().unwrap();
    files.upcast()
}
