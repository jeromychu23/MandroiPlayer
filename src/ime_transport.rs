//! Private ADB smart socket. No text in process arguments, broadcasts or logs.
use crate::{
    ime::{GuestImeAction, MANDROI_IME_PACKAGE},
    instance::{InstanceLock, IsolatedStore},
    lifecycle::{
        build_isolated_subprocess_env, verify_managed_instance_identity, CommandRunner,
        ScopedSystemRunner,
    },
    runtime::RuntimeProbe,
};
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
const TIMEOUT: Duration = Duration::from_secs(2);
fn denied() -> io::Error {
    io::Error::other("Managed IME unavailable")
}

pub struct Target {
    runner: ScopedSystemRunner,
    adb: PathBuf,
    store: IsolatedStore,
    lock: InstanceLock,
    port: u16,
}
impl Target {
    pub fn new(root: Option<PathBuf>, avd: &str, port: u16) -> io::Result<Self> {
        if port == 5037 || port == 0 || root.is_none() {
            return Err(denied());
        }
        let probe = RuntimeProbe::detect_with_data_dir(root.as_deref());
        let store = IsolatedStore::resolve(root).map_err(|_| denied())?;
        let lock = store.read_lock(avd).ok().flatten().ok_or_else(denied)?;
        if lock.avd_id != avd || lock.serial != format!("emulator-{}", lock.console_port) {
            return Err(denied());
        }
        let mut extra_env =
            build_isolated_subprocess_env(&store, probe.root.as_deref(), Some(port))
                .map_err(|_| denied())?;
        extra_env.insert("ADB_SERVER_SOCKET".into(), format!("tcp:127.0.0.1:{port}"));
        let target = Self {
            runner: ScopedSystemRunner { extra_env },
            adb: probe.adb.ok_or_else(denied)?,
            store,
            lock,
            port,
        };
        target.verify()?;
        Ok(target)
    }
    pub fn verify(&self) -> io::Result<()> {
        let current = self
            .store
            .read_lock(&self.lock.avd_id)
            .ok()
            .flatten()
            .ok_or_else(denied)?;
        if current.instance_uid != self.lock.instance_uid {
            return Err(denied());
        }
        verify_managed_instance_identity(&self.runner, &self.adb, &self.store, &self.lock, TIMEOUT)
            .map_err(|_| denied())
    }
    fn service(&self, name: &str) -> io::Result<TcpStream> {
        let mut socket = TcpStream::connect_timeout(&([127, 0, 0, 1], self.port).into(), TIMEOUT)?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        socket.set_nodelay(true)?;
        for request in [&format!("host:transport:{}", self.lock.serial), name] {
            write!(socket, "{:04x}{}", request.len(), request)?;
            let mut status = [0; 4];
            socket.read_exact(&mut status)?;
            if &status != b"OKAY" {
                return Err(denied());
            }
        }
        Ok(socket)
    }
    pub fn frame(&self) -> io::Result<eframe::egui::ColorImage> {
        let mut png = Vec::new();
        self.service("exec:screencap -p")?
            .take(32 << 20)
            .read_to_end(&mut png)?;
        let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .map_err(|_| denied())?
            .into_rgba8();
        Ok(eframe::egui::ColorImage::from_rgba_unmultiplied(
            [image.width() as _, image.height() as _],
            &image,
        ))
    }
    pub fn tap(&self, x: u32, y: u32) -> io::Result<()> {
        let mut stream = self.service(&format!("exec:input tap {x} {y}"))?;
        io::copy(&mut stream, &mut io::sink())?;
        Ok(())
    }
    pub fn connect(&self) -> io::Result<Channel> {
        let args = [
            "-s",
            &self.lock.serial,
            "shell",
            "am",
            "broadcast",
            "-a",
            "io.github.mandroiplayer.ime.SESSION",
            "-p",
            MANDROI_IME_PACKAGE,
        ]
        .map(String::from);
        let result = self
            .runner
            .run(&self.adb, &args, TIMEOUT)
            .map_err(|_| denied())?;
        let name = result
            .stdout
            .split_once("data=\"")
            .and_then(|(_, s)| s.split_once('"'))
            .map(|(s, _)| s)
            .ok_or_else(denied)?;
        if !result.success
            || !name.starts_with("mandroi-")
            || name.len() != 44
            || !name[8..]
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
        {
            return Err(denied());
        }
        let socket = self.service(&format!("localabstract:{name}"))?;
        Ok(Channel {
            socket,
            seq: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros() as u64,
        })
    }
}
pub struct Channel {
    socket: TcpStream,
    seq: u64,
}
impl Channel {
    pub fn focus(&mut self) -> io::Result<u64> {
        self.request(0, 0, 0, &[])
    }
    pub fn send(&mut self, field: u64, action: &GuestImeAction) -> io::Result<bool> {
        self.seq += 1;
        let (op, bytes) = match action {
            GuestImeAction::CommitUtf8(text) => (1, text.as_bytes()),
            GuestImeAction::DeleteBackward(1) => (2, &[][..]),
            _ => return Err(denied()),
        };
        Ok(self.request(op, field, self.seq, bytes)? != 0)
    }
    fn request(&mut self, op: u8, field: u64, id: u64, bytes: &[u8]) -> io::Result<u64> {
        let len = u16::try_from(bytes.len()).map_err(|_| denied())?;
        let mut packet = vec![op];
        packet.extend(field.to_be_bytes());
        packet.extend(id.to_be_bytes());
        packet.extend(len.to_be_bytes());
        packet.extend(bytes);
        self.socket.write_all(&packet)?;
        let mut result = [0; 8];
        self.socket.read_exact(&mut result)?;
        Ok(u64::from_be_bytes(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires a dedicated running PR3 WebView fixture, 720x1280, density 320"]
    fn private_fixture() -> io::Result<()> {
        use crate::native_ime::Session;
        use eframe::egui::{Event, ImeEvent};
        let mut session = Session::default();
        let pre = |s: &str| Event::Ime(ImeEvent::Preedit(s.into()));
        let commit = |s: &str| Event::Ime(ImeEvent::Commit(s.into()));
        let cancel = Event::Ime(ImeEvent::Disabled);
        let root = PathBuf::from(std::env::var("PR3_ROOT").unwrap());
        let port = std::env::var("PR3_PORT").unwrap().parse().unwrap();
        let t = Target::new(Some(root.clone()), "mandroiplayer-isolated-ime", port)?;
        let mut windows = String::new();
        t.service("exec:dumpsys window")?
            .take(4 << 20)
            .read_to_string(&mut windows)?;
        assert!(
            windows.lines().any(|line| line.contains("mCurrentFocus=")
                && line.contains(" io.mandroi.fixture/io.mandroi.fixture.Test}")),
            "PR3 fixture must be foreground in the guest"
        );
        let wait = || std::thread::sleep(Duration::from_millis(400));
        let tap = |x, y| -> io::Result<()> {
            t.verify()?;
            t.tap(x, y)?;
            wait();
            Ok(())
        };
        assert_eq!(t.frame()?.size, [720, 1280]);
        tap(246, 430)?;
        tap(180, 210)?;
        let mut c = t.connect()?;
        let a = c.focus()?;
        assert_ne!(a, 0);
        session.bind(a);
        assert!(session
            .batch(&[pre("ㄕㄨ"), pre("ㄕ"), pre("ㄕˋ")])
            .is_empty());
        let actions = session.batch(&[cancel.clone(), commit("試"), commit("試")]);
        assert_eq!(actions.len(), 1);
        assert!(c.send(a, &actions[0])?);
        assert!(session.batch(&[pre("ㄏㄠ"), cancel.clone()]).is_empty());
        for s in ["A", "b", "，", "9"] {
            let actions = session.batch(&[Event::Text(s.into())]);
            assert!(c.send(a, &actions[0])?);
            assert_eq!(c.request(1, a, c.seq, s.as_bytes())?, 0);
        }
        assert!(c.send(a, &GuestImeAction::DeleteBackward(1))?);
        tap(104, 428)?;
        tap(180, 210)?;
        let old = c.focus()?;
        assert_ne!(old, 0);
        session.bind(old);
        assert!(session.batch(&[pre("ㄏ")]).is_empty());
        tap(180, 310)?;
        let b = c.focus()?;
        assert_ne!(old, b);
        assert_ne!(b, 0);
        session.bind(b);
        assert!(session.batch(&[commit("殘"), pre("ㄏ")]).is_empty());
        session.bind(0);
        assert!(session.batch(&[commit("殘")]).is_empty());
        session.bind(b);
        assert!(session.batch(&[commit("殘")]).is_empty());
        assert!(!c.send(old, &GuestImeAction::CommitUtf8("殘".into()))?);
        for _ in 0..5 {
            wait();
            assert_eq!(c.focus()?, b);
        }
        tap(104, 428)?;
        tap(180, 310)?;
        let b = c.focus()?;
        session.bind(b);
        let actions = session.batch(&[pre("ㄏㄠ"), cancel, commit("好")]);
        assert_eq!(actions.len(), 1);
        assert!(c.send(b, &actions[0])?);
        assert_eq!(c.request(1, b, c.seq, "好".as_bytes())?, 0);
        for _ in 0..5 {
            wait();
            c.focus()?;
        }
        tap(104, 428)?;
        std::thread::sleep(Duration::from_secs(2));
        let img = t.frame()?;
        image::save_buffer(
            root.join("result.png"),
            &img.pixels
                .iter()
                .flat_map(|p| p.to_array())
                .collect::<Vec<_>>(),
            720,
            1280,
            image::ColorType::Rgba8,
        )
        .unwrap();
        Ok(())
    }
}
