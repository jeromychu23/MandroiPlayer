//! A dedicated VM surface. The panel and the external Qt window receive no events here.
use crate::{
    ime::{GuestImeAction, HostImeEvent, ImeSessionStateMachine},
    ime_transport::{Channel, Target},
};
use eframe::egui::*;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

#[derive(Default)]
pub(crate) struct Session {
    sm: ImeSessionStateMachine,
    field: u64,
    composing: bool,
}
impl Session {
    pub(crate) fn bind(&mut self, field: u64) {
        if field == self.field {
            return;
        }
        self.sm.handle_event(HostImeEvent::WindowBlur);
        self.composing = false;
        self.field = field;
        if field != 0 {
            self.sm.handle_event(HostImeEvent::WindowFocus);
            self.sm
                .handle_event(HostImeEvent::SwitchField(field.to_string()));
        }
    }
    pub(crate) fn batch(&mut self, events: &[Event]) -> Vec<GuestImeAction> {
        let mut actions = Vec::new();
        for (index, event) in events.iter().enumerate() {
            // On macOS winit queues empty Preedit(None) immediately before Commit.
            // egui-winit translates that empty preedit into Disabled.
            if matches!(event, Event::Ime(ImeEvent::Disabled | ImeEvent::Preedit(_)))
                && matches!(events.get(index + 1), Some(Event::Ime(ImeEvent::Commit(_))))
                && !matches!(event, Event::Ime(ImeEvent::Preedit(s)) if !s.is_empty())
            {
                continue;
            }
            if let Some(action) = self.input(event) {
                actions.push(action);
            }
        }
        actions
    }
    fn input(&mut self, ev: &Event) -> Option<GuestImeAction> {
        if self.field == 0 {
            return None;
        }
        let event = match ev {
            Event::Ime(ImeEvent::Preedit(s)) if !s.is_empty() => {
                self.composing = true;
                HostImeEvent::Preedit(s.clone())
            }
            Event::Ime(ImeEvent::Disabled | ImeEvent::Preedit(_)) => {
                self.composing = false;
                HostImeEvent::CancelPreedit
            }
            Event::Ime(ImeEvent::Commit(s)) if self.composing => {
                self.composing = false;
                HostImeEvent::Commit(s.clone())
            }
            Event::Text(s) if !self.composing => HostImeEvent::Commit(s.clone()),
            Event::Key {
                key: Key::Escape,
                pressed: true,
                ..
            } => {
                self.composing = false;
                HostImeEvent::CancelPreedit
            }
            Event::Key {
                key: Key::Backspace,
                pressed: true,
                ..
            } if !self.composing => HostImeEvent::Backspace,
            _ => return None,
        };
        self.sm.handle_event(event)
    }
}

enum Command {
    Tap(u32, u32),
    Input(u64, GuestImeAction),
}
#[derive(Default)]
struct View {
    frame: Option<ColorImage>,
    field: u64,
    epoch: u64,
    failed: bool,
}
pub struct Window {
    session: Session,
    view: Arc<Mutex<View>>,
    epoch: Arc<AtomicU64>,
    tx: SyncSender<(u64, Command)>,
    texture: Option<TextureHandle>,
    anchor: Vec2,
    focused: bool,
}
impl Window {
    pub fn new(target: Target, ctx: Context) -> Self {
        let (tx, rx) = mpsc::sync_channel(64);
        let view = Arc::new(Mutex::new(View::default()));
        let epoch = Arc::new(AtomicU64::new(1));
        let shared = view.clone();
        let current = epoch.clone();
        thread::spawn(move || {
            let mut channel: Option<Channel> = None;
            loop {
                let cmd = match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(c) => Some(c),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                };
                let generation = current.load(Ordering::Acquire);
                let result = (|| -> std::io::Result<_> {
                    target.verify()?;
                    for (token, command) in cmd.into_iter().chain(rx.try_iter()) {
                        if token != current.load(Ordering::Acquire) {
                            continue;
                        }
                        match command {
                            Command::Tap(x, y) => {
                                target.tap(x, y)?;
                                thread::sleep(Duration::from_millis(90));
                            }
                            Command::Input(field, action) => {
                                if let Some(c) = channel.as_mut() {
                                    if !c.send(field, &action)? {
                                        return Err(std::io::Error::other("Focus changed"));
                                    }
                                }
                            }
                        }
                    }
                    let frame = target.frame()?;
                    if channel.is_none() {
                        channel = target.connect().ok()
                    }
                    let field = match channel.as_mut() {
                        Some(c) => c.focus()?,
                        None => 0,
                    };
                    Ok((frame, field))
                })();
                let mut state = shared.lock().unwrap();
                match result {
                    Ok((frame, field)) => {
                        *state = View {
                            frame: Some(frame),
                            field,
                            epoch: generation,
                            failed: false,
                        }
                    }
                    Err(_) => {
                        channel = None;
                        *state = View {
                            failed: true,
                            ..View::default()
                        };
                        current.fetch_add(1, Ordering::AcqRel);
                    }
                }
                ctx.request_repaint();
            }
        });
        Self {
            session: Session::default(),
            view,
            epoch,
            tx,
            texture: None,
            anchor: vec2(0.1, 0.1),
            focused: false,
        }
    }
    fn invalidate(&mut self) {
        self.session.bind(0);
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }
    fn queue(&mut self, command: Command) {
        if self
            .tx
            .try_send((self.epoch.load(Ordering::Acquire), command))
            .is_err()
        {
            self.invalidate()
        }
    }
}
impl eframe::App for Window {
    fn update(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.render(ctx);
    }
}
impl Window {
    fn render(&mut self, ctx: &Context) {
        let focused = ctx.input(|i| {
            i.focused
                && !i
                    .events
                    .iter()
                    .any(|ev| matches!(ev, Event::WindowFocused(false)))
        });
        if !focused && self.focused {
            self.invalidate()
        }
        self.focused = focused;
        let (frame, field, failed) = {
            let mut v = self.view.lock().unwrap();
            let ready = focused && v.epoch == self.epoch.load(Ordering::Acquire);
            (v.frame.take(), if ready { v.field } else { 0 }, v.failed)
        };
        self.session.bind(field);
        if let Some(img) = frame {
            if let Some(tex) = &mut self.texture {
                tex.set(img, TextureOptions::LINEAR)
            } else {
                self.texture = Some(ctx.load_texture("managed-vm", img, TextureOptions::LINEAR))
            }
        }
        CentralPanel::default().show(ctx, |ui| {
            if failed {
                ui.label("Managed VM disconnected. Input suspended.");
                return;
            }
            let Some(tex) = &self.texture else {
                ui.spinner();
                return;
            };
            let size = tex.size_vec2();
            let fit = ui.available_size() / size;
            let resp =
                ui.add(Image::new((tex.id(), size * fit.x.min(fit.y))).sense(Sense::click()));
            let rect = resp.rect;
            if ctx.output(|o| o.num_completed_passes == 0) {
                if let Some(pos) = resp.interact_pointer_pos().filter(|_| resp.clicked()) {
                    self.invalidate();
                    self.anchor = (pos - rect.min) / rect.size();
                    let p = self.anchor * size;
                    self.queue(Command::Tap(p.x as u32, p.y as u32));
                    return;
                }
                if ctx.input(|i| i.pointer.any_down() || i.pointer.any_pressed()) {
                    self.invalidate();
                    return;
                }
                if self.session.field != 0 {
                    for action in ctx.input(|i| self.session.batch(&i.events)) {
                        self.queue(Command::Input(field, action))
                    }
                }
            }
            if self.session.field != 0 {
                let pos = rect.min + self.anchor * rect.size();
                let caret = Rect::from_min_size(pos, vec2(2., 22.));
                ctx.output_mut(|o| {
                    o.ime = Some(output::IMEOutput {
                        rect: caret,
                        cursor_rect: caret,
                    })
                });
                let preedit = self.session.sm.active_preedit();
                if !preedit.is_empty() {
                    let galley = ui.painter().layout_no_wrap(
                        preedit.into(),
                        FontId::proportional(20.),
                        Color32::WHITE,
                    );
                    ui.painter().rect_filled(
                        Rect::from_min_size(pos, galley.size()).expand(3.),
                        3.,
                        Color32::BLACK,
                    );
                    ui.painter().galley(pos, galley, Color32::WHITE);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pre() -> Event {
        Event::Ime(ImeEvent::Preedit("ㄏㄠ".into()))
    }
    fn commit() -> Event {
        Event::Ime(ImeEvent::Commit("好".into()))
    }

    #[test]
    fn vm_surface_resize_blur_and_commit() {
        let ctx = Context::default();
        let (tx, rx) = mpsc::sync_channel(8);
        let mut window = Window {
            session: Session::default(),
            view: Arc::new(Mutex::new(View {
                frame: Some(ColorImage::new([72, 128], Color32::BLACK)),
                field: 7,
                epoch: 1,
                failed: false,
            })),
            epoch: Arc::new(AtomicU64::new(1)),
            tx,
            texture: None,
            anchor: vec2(0.3, 0.2),
            focused: false,
        };
        let mut render = |size: f32, focused: bool, events: Vec<Event>| {
            ctx.run(
                RawInput {
                    focused,
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(size, size))),
                    ..Default::default()
                },
                |ctx| window.render(ctx),
            )
            .platform_output
            .ime
        };
        let before = render(300., true, vec![pre()]).unwrap();
        let after = render(500., true, vec![]).unwrap();
        assert_ne!(before.rect, after.rect);
        assert!(rx.try_recv().is_err());
        render(
            500.,
            true,
            vec![Event::Ime(ImeEvent::Disabled), commit(), commit()],
        );
        assert!(
            matches!(rx.try_recv(),Ok((1,Command::Input(7,GuestImeAction::CommitUtf8(s)))) if s=="好")
        );
        render(500., true, vec![pre()]);
        assert!(render(500., false, vec![commit()]).is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn cancel_switch_blur_and_late_commit_are_silent() {
        let mut s = Session::default();
        assert!(s.batch(&[Event::Text("A".into())]).is_empty());
        s.bind(1);
        assert!(s.batch(&[pre(), Event::Ime(ImeEvent::Disabled)]).is_empty());
        assert!(s.batch(&[commit(), pre()]).is_empty());
        s.bind(2);
        assert!(s.batch(&[commit(), pre()]).is_empty());
        s.bind(0);
        assert!(s.batch(&[commit(), Event::Text("b".into())]).is_empty());
        s.bind(2);
        assert!(s.batch(&[commit()]).is_empty());
    }

    #[test]
    fn repaint_resize_and_mac_commit() {
        let mut s = Session::default();
        s.bind(7);
        assert!(s.batch(&[pre()]).is_empty());
        s.bind(7);
        assert!(s.batch(&[]).is_empty());
        assert_eq!(s.sm.active_preedit(), "ㄏㄠ");
        assert_eq!(
            s.batch(&[
                Event::Ime(ImeEvent::Disabled),
                commit(),
                commit(),
                Event::Text("a".into())
            ]),
            [
                GuestImeAction::CommitUtf8("好".into()),
                GuestImeAction::CommitUtf8("a".into())
            ]
        );
    }
}
