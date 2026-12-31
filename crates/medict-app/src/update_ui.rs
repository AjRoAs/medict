//! The window that offers a new version (`ui/update.slint`): install it now,
//! when medict closes, or never.

use crate::markdown::to_styled_markdown;
use crate::{Tray, UpdateBreaks, UpdateStage, UpdateState, UpdateWindow};
use log::warn;
use medict_core::update::{Breaking, Update};
use medict_core::{Core, CoreEvent, DictationState};
use slint::winit_030::{winit, WinitWindowAccessor};
use slint::{ComponentHandle, StyledText};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Weak;

/// medict is quitting to update, and opens again afterwards.
pub static RESTART: AtomicBool = AtomicBool::new(false);

struct Ui {
    window: UpdateWindow,
    core: Weak<Core>,
    tray: slint::Weak<Tray>,
    language: &'static str,
    update: Option<Update>,
    /// Stops the download in progress.
    cancel: Option<Box<dyn Fn()>>,
    /// Number of the download in progress: news of an older one are ignored.
    download: u64,
    dictating: bool,
    /// A new version was found while dictating.
    show_later: bool,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

/// From any thread. In the event loop, so that no callback finds `UI` borrowed.
fn later(f: impl FnOnce(&mut Ui) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        UI.with_borrow_mut(|ui| ui.as_mut().map(f));
    });
}

pub fn install(
    window: UpdateWindow,
    core: Weak<Core>,
    tray: slint::Weak<Tray>,
    language: &'static str,
) {
    let state = window.global::<UpdateState>();
    state.set_current(env!("CARGO_PKG_VERSION").into());
    state.on_now(|| later(|ui| ui.start(true)));
    state.on_on_close(|| later(|ui| ui.start(false)));
    state.on_skip(|| later(Ui::skip));
    state.on_cancel(|| {
        later(|ui| {
            if let Some(cancel) = &ui.cancel {
                cancel();
            }
        })
    });
    UI.set(Some(Ui {
        window,
        core,
        tray,
        language,
        update: None,
        cancel: None,
        download: 0,
        dictating: false,
        show_later: false,
    }));
}

/// Offers `update`. When the user asked for it, its window takes the focus;
/// otherwise it must not: they may be writing in another program.
pub fn offer(update: Update, asked: bool) {
    later(move |ui| ui.offer(update, asked));
}

pub fn core_event(event: &CoreEvent) {
    match event {
        CoreEvent::UpdateFound(update) => offer(update.clone(), false),
        CoreEvent::State(state) => {
            let dictating = *state != DictationState::Idle;
            later(move |ui| {
                ui.dictating = dictating;
                if dictating {
                    return;
                }
                if ui.state().get_stage() == UpdateStage::Waiting {
                    ui.restart();
                } else if std::mem::take(&mut ui.show_later) {
                    ui.show(false);
                }
            });
        }
        CoreEvent::Training(_) => later(Ui::sync_training),
        _ => {}
    }
}

impl Ui {
    fn state(&self) -> UpdateState<'_> {
        self.window.global()
    }

    fn offer(&mut self, update: Update, asked: bool) {
        // Not under the feet of a download.
        if self.cancel.is_none() {
            let styled = |markdown: &str| {
                // No headings in a section, so their colour does not matter.
                StyledText::from_markdown(&to_styled_markdown(markdown, "#808080"))
                    .unwrap_or_else(|_| StyledText::from_plain_text(markdown))
            };
            let state = self.state();
            let news = update.news(self.language);
            state.set_version(update.version.as_str().into());
            state.set_has_news(!news.is_empty());
            state.set_news(styled(&news));
            state.set_news_plain(news.replace('*', "").into());
            state.set_breaks(match update.breaking(self.language) {
                Breaking::Unstated => UpdateBreaks::Unstated,
                Breaking::Nothing => UpdateBreaks::Nothing,
                Breaking::Changes(changes) => {
                    state.set_changes(styled(&changes));
                    state.set_changes_plain(changes.replace('*', "").into());
                    UpdateBreaks::Changes
                }
            });
            let ready = self.core.upgrade().and_then(|c| c.ready_update());
            state.set_stage(if ready.as_ref() == Some(&update.version) {
                UpdateStage::Ready
            } else {
                UpdateStage::Offer
            });
            self.update = Some(update);
        }
        self.sync_training();
        if self.dictating && !asked {
            self.show_later = true;
        } else {
            self.show(asked);
        }
    }

    fn show(&self, focus: bool) {
        if let Err(e) = self.window.show() {
            warn!("Showing the update window: {e}");
        }
        self.window.window().with_winit_window(|w| {
            if focus {
                w.focus_window();
            } else {
                w.request_user_attention(Some(winit::window::UserAttentionType::Informational));
            }
        });
    }

    fn sync_training(&mut self) {
        let training = self.core.upgrade().is_some_and(|c| c.training().is_some());
        self.state().set_training(training);
    }

    /// Downloads the update, to install it `now` or when medict closes.
    fn start(&mut self, now: bool) {
        let (Some(core), Some(update)) = (self.core.upgrade(), self.update.clone()) else {
            return;
        };
        self.state().set_progress(0.0);
        self.state().set_stage(UpdateStage::Downloading);
        self.download += 1;
        let id = self.download;
        let progress = move |done: u64, total: u64| {
            later(move |ui| {
                if ui.download == id {
                    ui.state().set_progress(done as f32 / total.max(1) as f32);
                }
            });
        };
        let done = move |result: anyhow::Result<bool>| {
            later(move |ui| {
                if ui.download == id {
                    ui.downloaded(result, now);
                }
            });
        };
        self.cancel = Some(Box::new(core.download_update(update, progress, done)));
    }

    fn downloaded(&mut self, result: anyhow::Result<bool>, now: bool) {
        self.cancel = None;
        self.sync_training();
        let state = self.state();
        match result {
            Ok(true) if now && !state.get_training() => {
                if self.dictating {
                    state.set_stage(UpdateStage::Waiting);
                } else {
                    self.restart();
                }
            }
            Ok(true) => state.set_stage(UpdateStage::Ready),
            Ok(false) => state.set_stage(UpdateStage::Offer),
            Err(e) => {
                warn!("Updating: {e:#}");
                state.set_error(format!("{e:#}").into());
                state.set_stage(UpdateStage::Failed);
            }
        }
    }

    /// Quits; `main` runs the installer at the very end.
    fn restart(&self) {
        RESTART.store(true, Ordering::SeqCst);
        let _ = self.window.hide();
        if let Some(tray) = self.tray.upgrade() {
            tray.invoke_quit();
        }
    }

    fn skip(&mut self) {
        let (Some(core), Some(update)) = (self.core.upgrade(), &self.update) else {
            return;
        };
        match core.skip_update(&update.version) {
            Ok(()) => {
                let _ = self.window.hide();
            }
            Err(e) => {
                self.state().set_error(format!("{e:#}").into());
                self.state().set_stage(UpdateStage::Failed);
            }
        }
    }
}
