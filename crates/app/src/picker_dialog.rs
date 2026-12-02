//! Arke as the Open / Save Common Item Dialog for other Windows apps (`crates/dialog`).
//!
//! `arke_dialog.dll` starts `arke.exe --pick <pipe>` (or forwards to the resident Arke over its
//! single-instance pipe). We read the [`Request`] from `<pipe>`, open an Arke window with a
//! Windows Explorer-style picker footer (File name box, Save as / Files of type selector,
//! OK / Cancel, and a per-app fallback to Windows' dialog), and write the [`Response`] back
//! before closing.

use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::time::Instant;

use arke_dialog::proto::{Mode, Request, Response, first_ext, read_msg, write_msg};
use gpui::{
    App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable, KeyDownEvent, SharedString,
    Size, TitlebarOptions, Window, WindowBounds, WindowOptions, div, prelude::*, px, size,
};

use crate::app_windows::{bring_to_front, home_folder};
use crate::components::{Button, ButtonVariant, field};
use crate::explorer::{Explorer, Services};
use crate::text_input::{InputEvent, TextInput};
use crate::workspace::Workspace;
use crate::{platform, theme};

/// Compact dialog size (clamped to 90% of the primary display).
fn picker_window_size(cx: &App) -> Size<gpui::Pixels> {
    let want = size(px(860.), px(560.));
    let Some(screen) = cx.primary_display().map(|d| d.visible_bounds().size) else {
        return want;
    };
    size(
        want.width.min(screen.width * 0.90),
        want.height.min(screen.height * 0.90),
    )
}

/// Opens a picker window for `pipe_name`. Returns `true` if the window opened.
pub(crate) fn open(cx: &mut App, services: &Services, pipe_name: String) -> bool {
    let mut pipe = match OpenOptions::new().read(true).write(true).open(&pipe_name) {
        Ok(file) => file,
        Err(err) => {
            log::warn!("picker_dialog: cannot open pipe {pipe_name}: {err}");
            return false;
        }
    };
    let req: Request = match read_msg(&mut pipe) {
        Ok(req) => req,
        Err(err) => {
            log::warn!("picker_dialog: bad request on {pipe_name}: {err}");
            return false;
        }
    };

    let start_path = req
        .folder
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(home_folder);

    let title: SharedString = if !req.title.trim().is_empty() {
        req.title.clone().into()
    } else if !req.app.is_empty() {
        format!("Arke — {}", req.app).into()
    } else {
        "Arke".into()
    };

    let services = services.clone();
    let window_bounds = WindowBounds::Windowed(Bounds::centered(None, picker_window_size(cx), cx));
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(window_bounds),
            titlebar: Some(TitlebarOptions {
                title: Some(title),
                appears_transparent: true,
                ..Default::default()
            }),
            focus: true,
            window_min_size: Some(size(theme::scaled_px(640.), theme::scaled_px(420.))),
            window_background: if theme::mica() {
                gpui::WindowBackgroundAppearance::MicaBackdrop
            } else {
                gpui::WindowBackgroundAppearance::Opaque
            },
            ..Default::default()
        },
        move |window, cx| {
            if let Some(hwnd) = crate::shell::window_ref(window) {
                platform::sys::label_app_window(hwnd);
            }
            bring_to_front(window, None);
            cx.new(|cx| PickerWindow::new(services, start_path, req, pipe, window, cx))
        },
    );
    match opened {
        Ok(_) => {
            cx.activate(true);
            true
        }
        Err(err) => {
            log::error!("picker_dialog: cannot open window: {err:#}");
            false
        }
    }
}

struct PickerWindow {
    workspace: Entity<Workspace>,
    req: Request,
    pipe: Option<File>,
    name_input: Entity<TextInput>,
    filter_ix: Cell<u32>,
    touched: Cell<bool>,
    overwrite_confirm: Option<PathBuf>,
    last_selection: Vec<PathBuf>,
    focus: FocusHandle,
    _input_sub: gpui::Subscription,
}

impl Drop for PickerWindow {
    fn drop(&mut self) {
        if let Some(mut file) = self.pipe.take() {
            let _ = write_msg(
                &mut file,
                &Response {
                    ok: false,
                    paths: Vec::new(),
                    filter_index: self.filter_ix.get(),
                    windows: false,
                },
            );
        }
    }
}

impl PickerWindow {
    fn new(
        services: Services,
        start_path: PathBuf,
        req: Request,
        pipe: File,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let workspace = cx.new(|cx| {
            Workspace::new(
                services,
                start_path,
                false,
                None,
                None,
                Instant::now(),
                window,
                cx,
            )
        });
        let name_input = cx.new(|cx| {
            let mut input = TextInput::new("File name", cx);
            if !req.file_name.is_empty() {
                input.set_text(req.file_name.clone(), cx);
            }
            input
        });
        let input_sub = cx.subscribe_in(&name_input, window, Self::on_name_input);
        if req.mode == Mode::Save {
            window.focus(&name_input.focus_handle(cx), cx);
        }
        let filter_ix = Cell::new(req.filter_index.max(1));

        cx.observe(&workspace, |this, _, cx| {
            this.sync_selection(cx);
        })
        .detach();

        Self {
            workspace,
            req,
            pipe: Some(pipe),
            name_input,
            filter_ix,
            touched: Cell::new(false),
            overwrite_confirm: None,
            last_selection: Vec::new(),
            focus: cx.focus_handle(),
            _input_sub: input_sub,
        }
    }

    fn on_name_input(
        &mut self,
        _: &Entity<TextInput>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Confirm => self.confirm(window, cx),
            InputEvent::Cancel => {
                if self.overwrite_confirm.take().is_some() {
                    cx.notify();
                } else {
                    self.cancel(window, cx);
                }
            }
            InputEvent::Changed => {
                self.touched.set(true);
                if self.overwrite_confirm.take().is_some() {
                    cx.notify();
                }
            }
        }
    }

    fn current_folder(&self, cx: &App) -> PathBuf {
        self.workspace
            .read(cx)
            .active_view()
            .read(cx)
            .model
            .as_ref()
            .map_or_else(home_folder, |m| m.path.clone())
    }

    fn selected_paths(&self, cx: &App) -> Vec<PathBuf> {
        let explorer: &Explorer = self.workspace.read(cx).active_view().read(cx);
        let Some(model) = explorer.model.as_ref() else {
            return Vec::new();
        };
        if explorer.selection.is_empty() {
            return Vec::new();
        }
        model
            .entries
            .iter()
            .filter(|e| explorer.selection.contains(&e.name))
            .map(|e| model.path.join(&*e.name))
            .collect()
    }

    fn sync_selection(&mut self, cx: &mut Context<Self>) {
        let selected = self.selected_paths(cx);
        if selected == self.last_selection {
            return;
        }
        self.last_selection.clone_from(&selected);
        self.overwrite_confirm = None;

        if selected.is_empty() {
            return;
        }
        if self.req.mode == Mode::Save && !self.touched.get() {
            // Keep the app's suggested Save filename until the user actually picks an item.
            self.touched.set(true);
            return;
        }
        let text = if selected.len() == 1 {
            selected[0]
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned())
        } else {
            selected
                .iter()
                .filter_map(|p| p.file_name())
                .map(|n| format!("\"{}\"", n.to_string_lossy()))
                .collect::<Vec<_>>()
                .join(" ")
        };
        if !text.is_empty() {
            self.name_input.update(cx, |input, cx| {
                input.set_text(text, cx);
            });
        }
    }

    fn answer(&mut self, resp: Response, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut file) = self.pipe.take() {
            let _ = write_msg(&mut file, &resp);
        }
        window.defer(cx, |window, _| window.remove_window());
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.answer(
            Response {
                ok: false,
                paths: Vec::new(),
                filter_index: self.filter_ix.get(),
                windows: false,
            },
            window,
            cx,
        );
    }

    fn active_filter_spec(&self) -> &str {
        self.req
            .filters
            .get(self.filter_ix.get().saturating_sub(1) as usize)
            .map_or("", |f| f.spec.as_str())
    }

    fn ok_button_label(&self, cx: &App) -> SharedString {
        if self.req.mode == Mode::Open
            && !self.req.folder_label.is_empty()
            && self.selected_paths(cx).first().is_some_and(|p| p.is_dir())
        {
            return self.req.folder_label.clone().into();
        }
        if !self.req.ok_label.trim().is_empty() {
            return self.req.ok_label.clone().into();
        }
        match self.req.mode {
            Mode::Open => "Open".into(),
            Mode::Save => "Save".into(),
            Mode::Folder => "Select Folder".into(),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Folder, Open, and Save confirmation paths in one place"
    )]
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self.current_folder(cx);
        let selected = self.selected_paths(cx);
        let typed = self.name_input.read(cx).text().trim().to_owned();

        match self.req.mode {
            Mode::Folder => {
                let chosen = selected.into_iter().find(|p| p.is_dir()).unwrap_or(folder);
                self.answer(
                    Response {
                        ok: true,
                        paths: vec![chosen.to_string_lossy().into_owned()],
                        filter_index: self.filter_ix.get(),
                        windows: false,
                    },
                    window,
                    cx,
                );
            }
            Mode::Open => {
                let paths: Vec<PathBuf> = if !selected.is_empty() {
                    if self.req.folder_label.is_empty() {
                        selected.into_iter().filter(|p| !p.is_dir()).collect()
                    } else {
                        selected
                    }
                } else if !typed.is_empty() {
                    let candidate = PathBuf::from(&typed);
                    let resolved = if candidate.is_absolute() {
                        candidate
                    } else {
                        folder.join(candidate)
                    };
                    if resolved.exists() {
                        vec![resolved]
                    } else {
                        Vec::new()
                    }
                } else if !self.req.folder_label.is_empty() {
                    vec![folder]
                } else {
                    Vec::new()
                };
                if paths.is_empty() {
                    return;
                }
                let paths = if self.req.multi {
                    paths
                } else {
                    paths.into_iter().take(1).collect()
                };
                self.answer(
                    Response {
                        ok: true,
                        paths: paths
                            .into_iter()
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect(),
                        filter_index: self.filter_ix.get(),
                        windows: false,
                    },
                    window,
                    cx,
                );
            }
            Mode::Save => {
                if typed.is_empty() {
                    return;
                }
                let candidate = PathBuf::from(&typed);
                let mut target = if candidate.is_absolute() {
                    candidate
                } else {
                    folder.join(candidate)
                };
                if target.extension().is_none() {
                    let ext = if self.req.default_ext.is_empty() {
                        first_ext(self.active_filter_spec())
                    } else {
                        Some(self.req.default_ext.clone())
                    };
                    if let Some(ext) = ext {
                        target.set_extension(ext);
                    }
                }
                if self.req.overwrite_prompt
                    && target.exists()
                    && self.overwrite_confirm.as_ref() != Some(&target)
                {
                    self.overwrite_confirm = Some(target);
                    cx.notify();
                    return;
                }
                self.answer(
                    Response {
                        ok: true,
                        paths: vec![target.to_string_lossy().into_owned()],
                        filter_index: self.filter_ix.get(),
                        windows: false,
                    },
                    window,
                    cx,
                );
            }
        }
    }

    fn cycle_filter(&mut self, cx: &mut Context<Self>) {
        if self.req.filters.is_empty() {
            return;
        }
        let len = u32::try_from(self.req.filters.len()).unwrap_or(1);
        let next = (self.filter_ix.get() % len) + 1;
        self.filter_ix.set(next);
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            if self.overwrite_confirm.take().is_some() {
                cx.notify();
            } else {
                self.cancel(window, cx);
            }
        } else if event.keystroke.key == "enter" {
            self.confirm(window, cx);
        }
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Windows Explorer-style 3-row picker footer"
    )]
    fn render_footer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let name_label = if self.req.mode == Mode::Folder {
            "Folder:"
        } else {
            "File name:"
        };
        let type_label = if self.req.mode == Mode::Save {
            "Save as type:"
        } else {
            "Files of type:"
        };
        let filter_label: Option<SharedString> = self
            .req
            .filters
            .get(self.filter_ix.get().saturating_sub(1) as usize)
            .map(|f| format!("{} ({})", f.name, f.spec).into());
        let ok_label = self.ok_button_label(cx);
        let overwrite = self
            .overwrite_confirm
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| format!("Replace existing \"{}\"?", n.to_string_lossy()));

        div()
            .w_full()
            .px(theme::s_16())
            .py(theme::s_12())
            .border_t_1()
            .border_color(theme::line())
            .bg(theme::surface())
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .w(px(96.))
                            .text_size(theme::fs_12())
                            .text_color(theme::text_muted())
                            .child(name_label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(field(&self.name_input, window, cx)),
                    ),
            )
            .when_some(filter_label, |el, label| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme::s_8())
                        .child(
                            div()
                                .w(px(96.))
                                .text_size(theme::fs_12())
                                .text_color(theme::text_muted())
                                .child(type_label),
                        )
                        .child(
                            div().flex_1().min_w(px(0.)).child(
                                Button::new("picker-filter", label)
                                    .variant(ButtonVariant::Standard)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cycle_filter(cx);
                                    })),
                            ),
                        ),
                )
            })
            .child(
                div()
                    .pt(theme::s_4())
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .child(div().flex_1())
                    .when_some(overwrite, |el, msg| {
                        el.child(
                            div()
                                .text_size(theme::fs_12())
                                .text_color(theme::text())
                                .child(msg),
                        )
                    })
                    .child(
                        Button::new("picker-ok", ok_label)
                            .variant(ButtonVariant::Primary)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm(window, cx);
                            })),
                    )
                    .child(
                        Button::new("picker-cancel", "Cancel")
                            .variant(ButtonVariant::Standard)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel(window, cx);
                            })),
                    ),
            )
    }
}

impl Focusable for PickerWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for PickerWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_1().min_h(px(0.)).child(self.workspace.clone()))
            .child(self.render_footer(window, cx))
    }
}
