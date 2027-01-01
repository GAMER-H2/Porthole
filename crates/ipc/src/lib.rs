//! The private protocol between Porthole and the few programs it trusts: the session, which says what is on the desk,
//! and surfaces, which are drawn by a `ui-host` or by the recovery tools. Ordinary apps use Wayland and never see this.
//!
//! Every message is one packet on a Unix `SEQPACKET` socket. Pixels travel in shared memory. A surface may not write to
//! a buffer it has committed until Porthole answers with [`ToSurface::Done`].

use std::{
    collections::VecDeque,
    io::{IoSlice, IoSliceMut},
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    path::Path,
};

use anyhow::{Context, Result, bail};
use rustix::{
    io::Errno,
    net::{
        AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
        SocketAddrUnix, SocketFlags, SocketType, accept_with, bind, connect, listen, recvmsg, sendmsg, socket_with,
    },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const VERSION: u16 = 1;
/// Bytes in one message. The default socket buffer of Linux is a bit larger.
pub const MAX: usize = 160 << 10;
const MAX_FDS: usize = 16;

/// Where Porthole listens, unless told otherwise.
pub fn default_path() -> std::path::PathBuf {
    match std::env::var_os("PORTHOLE_SOCKET") {
        Some(p) => p.into(),
        None => std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap_or("/tmp".into())).join("porthole.sock"),
    }
}

/// First message of a connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u16,
    pub role: Role,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Role {
    /// Says what is on the desk. One at a time; without one the desk is frozen.
    Session,
    Surface { target: Target, size: (f32, f32) },
    /// Injects input and takes screenshots. Only if Porthole was started with `--test`.
    Test,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Target {
    /// The content of a native window.
    Window(u64),
    /// The bar at the bottom, as wide as the screen.
    Panel,
    /// Opens above the bar with `shell("toggle", "launcher")` or the Super key.
    Launcher,
    /// Top right. Only what is painted takes input.
    Notices,
    /// Shown whenever the desk is frozen. It alone gets input then.
    Recovery,
    /// Above everything, also above a game in full screen. Only what is painted takes input. The user moves it once it
    /// has sent `shell("drag", "overlay")`.
    Overlay,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

// ---- Session --------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FromSession {
    View(View),
    /// Gives a window the keyboard, for example because the user just opened it.
    Focus(u64),
    /// Stops all input, dims the last frame and shows the recovery tools. `None` thaws.
    Freeze(Option<String>),
    /// Opens a Wayland socket for one run of an app, so its windows are known to be its own.
    Listen { run: u64, path: String },
    /// That run is over.
    Unlisten { run: u64 },
    /// Asks a Wayland window to close.
    CloseLocal { local: u64 },
    /// The server is slow to answer. Shows a small sign, and nothing else changes.
    Stalled(bool),
    /// How to use the monitors. Answered by [`Event::Monitors`].
    Display(Display),
    /// Whether to send [`Event::Pace`] every second.
    Watch(bool),
    /// Whether the screen may wait for a window that is alone on it, which it may by default.
    Vrr(bool),
}

/// How pictures reached the screen in the last second.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pace {
    /// Pictures that were shown.
    pub shown: f32,
    /// Pictures that the window in front has drawn, if it is a Wayland window of this PC.
    pub drawn: Option<f32>,
    /// Longest time between two of those, in milliseconds.
    pub gap: f32,
    /// Longest time that one of those waited for its turn on the screen, in milliseconds.
    pub wait: f32,
    /// Longest time it took to put a picture together, in milliseconds.
    pub draw: f32,
    /// Thousandths of a hertz.
    pub rate: u32,
    /// The screen waits for the window in front.
    pub vrr: bool,
    /// The window in front is shown without a copy.
    pub direct: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    /// The socket it is plugged in to, such as `DP-1`.
    pub id: String,
    pub name: String,
    /// Largest and fastest first.
    pub modes: Vec<Mode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Mode {
    pub w: u32,
    pub h: u32,
    /// Thousandths of a hertz.
    pub rate: u32,
}

/// What is on the screen now.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Look {
    pub monitor: String,
    pub mode: Mode,
    pub scale: f32,
}

/// What was chosen. Porthole decides about what is `None`, and about what can't be done.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Display {
    pub monitor: Option<String>,
    pub mode: Option<Mode>,
    pub scale: Option<f32>,
}

/// What this screen shows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct View {
    pub space: u32,
    /// The space's own size. All of it is scaled to fit the screen.
    pub size: (f32, f32),
    pub windows: Vec<Win>,
    /// The latest [`ToSession`] serial that this takes into account. Porthole keeps its own idea of a window that the
    /// user changed after that.
    pub seen: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Win {
    pub id: u64,
    pub title: String,
    pub kind: WinKind,
    /// The whole window with its title bar, in the space's units.
    pub rect: Rect,
    pub z: u64,
    pub state: State,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WinKind {
    Native,
    /// A Wayland window of this PC.
    Local(u64),
    /// Runs on another PC. The icon is a PNG file.
    Elsewhere { host: String, icon: Option<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Normal,
    Maximized,
    Fullscreen,
    Minimized,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToSession {
    pub serial: u64,
    pub event: Event,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// Room for a space: the screen without the bar.
    Screen { w: u32, h: u32 },
    Place { window: u64, rect: Rect },
    Raise { window: u64 },
    SetState { window: u64, state: State },
    Close { window: u64 },
    MoveHere { window: u64 },
    Opened { run: u64, local: u64, title: String, size: (f32, f32) },
    Retitled { local: u64, title: String },
    Closed { local: u64 },
    /// Super with left or right.
    NextSpace { back: bool },
    /// The desk is frozen now, and this was the last frame before it.
    Frozen,
    /// What is plugged in and what is in use, at first and after every change.
    Monitors { all: Vec<Monitor>, look: Look },
    /// A key for the volume.
    Volume(Volume),
    /// Every second, after [`FromSession::Watch`].
    Pace(Pace),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Volume {
    Up,
    Down,
    Mute,
}

// ---- Surfaces -------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FromSurface {
    /// Everything that changed since the last commit, shown at once. The buffers of `paints` that are new come along as
    /// file descriptors, in order.
    Commit { serial: u64, layers: Vec<Layer>, paints: Vec<Paint>, removed: Vec<u64> },
    Cursor(Cursor),
    Copy(String),
    /// `shell("toggle", "launcher")` and `shell("close", …)` in an app with rights to it.
    Shell { command: String, arg: String },
}

/// Where a layer goes. Porthole owns the scroll offset and runs the animation, so neither waits for its app.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    pub key: u64,
    pub parent: Option<u64>,
    pub order: u32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub viewport: Option<(f32, f32)>,
    pub scroll_to: Option<f32>,
    pub opacity: f32,
    pub dx: f32,
    pub dy: f32,
    pub scale: f32,
    pub ms: f32,
    /// Control points of a cubic curve.
    pub easing: [f32; 4],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Paint {
    pub key: u64,
    /// A new buffer comes with this message. Otherwise it is the one the layer has.
    pub fresh: bool,
    /// Red, green, blue and alpha, premultiplied, without padding.
    pub w: u32,
    pub h: u32,
    /// Pixels per unit the buffer was drawn at.
    pub scale: f32,
    /// First row of the content that the buffer holds, in pixels.
    pub top: i32,
    pub damage: [u32; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cursor {
    Default,
    Pointer,
    Text,
    Grab,
    ResizeH,
    ResizeV,
    ResizeNwse,
    ResizeNesw,
    Wait,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ToSurface {
    Configure { w: f32, h: f32, scale: f32, visible: bool },
    /// A commit has been read. Its buffers can be written again.
    Done { serial: u64 },
    Pointer { x: f32, y: f32, what: Pointer },
    Key { key: String, text: String, ctrl: bool, shift: bool, alt: bool },
    Active(bool),
    Scrolled { key: u64, to: f32 },
    Paste(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Pointer {
    Move,
    Leave,
    Down { button: Button, clicks: u8 },
    Up { button: Button },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
}

// ---- Tests ----------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FromTest {
    Move { x: f64, y: f64 },
    Button { button: Button, down: bool },
    Wheel { dy: f64 },
    /// An evdev key code.
    Key { code: u32, down: bool },
    /// Writes a PNG once everything before this has been drawn.
    Shot { path: String },
    Info,
    ResetStats,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Info {
    pub screen: (u32, u32),
    pub frozen: Option<String>,
    pub space: u32,
    pub windows: Vec<(u64, String, Rect)>,
    pub surfaces: usize,
    pub frames: u64,
    /// Milliseconds from an input event to the end of drawing the first frame that shows it, one per frame.
    pub input_to_frame: Vec<f32>,
    /// Milliseconds spent on drawing, one per frame.
    pub draw: Vec<f32>,
    pub launcher: bool,
    /// Milliseconds that each picture of a Wayland window waited until it was drawn.
    pub waits: Vec<f32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ToTest {
    Done,
    Info(Info),
    Error(String),
}

// ---- Transport ------------------------------------------------------------------------------------------------------

pub fn listener(path: &Path) -> Result<OwnedFd> {
    let _ = std::fs::remove_file(path);
    let s = socket_with(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC | SocketFlags::NONBLOCK, None)?;
    bind(&s, &SocketAddrUnix::new(path)?).with_context(|| format!("can't listen on {}", path.display()))?;
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    listen(&s, 32)?;
    Ok(s)
}

pub fn accept(l: impl AsFd) -> Result<Option<Conn>> {
    match accept_with(l, SocketFlags::CLOEXEC | SocketFlags::NONBLOCK) {
        Ok(fd) => Ok(Some(Conn::new(fd))),
        Err(Errno::AGAIN | Errno::INTR) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// One end of a connection. Sending never blocks: what doesn't fit waits here until [`Conn::flush`].
pub struct Conn {
    fd: OwnedFd,
    waiting: VecDeque<(Vec<u8>, Vec<OwnedFd>)>,
    buf: Vec<u8>,
}

impl AsFd for Conn {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Conn {
    pub fn new(fd: OwnedFd) -> Self {
        Self { fd, waiting: VecDeque::new(), buf: vec![0; MAX] }
    }

    pub fn connect(path: &Path, role: Role) -> Result<Self> {
        let s = socket_with(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None)?;
        connect(&s, &SocketAddrUnix::new(path)?).with_context(|| format!("Porthole isn't listening on {}", path.display()))?;
        rustix::io::ioctl_fionbio(&s, true)?;
        let mut c = Self::new(s);
        c.send(&Hello { version: VERSION, role })?;
        Ok(c)
    }

    pub fn send(&mut self, m: &impl Serialize) -> Result<()> {
        self.send_with(m, vec![])
    }

    pub fn send_with(&mut self, m: &impl Serialize, fds: Vec<OwnedFd>) -> Result<()> {
        let b = postcard::to_stdvec(m)?;
        if b.len() > MAX || fds.len() > MAX_FDS {
            bail!("a message of {} bytes and {} buffers is too large", b.len(), fds.len());
        }
        self.waiting.push_back((b, fds));
        self.flush()?;
        if self.waiting.len() > 4096 {
            bail!("the other side has stopped reading");
        }
        Ok(())
    }

    /// Whether something still waits for room in the socket.
    pub fn is_behind(&self) -> bool {
        !self.waiting.is_empty()
    }

    pub fn flush(&mut self) -> Result<()> {
        while let Some((b, fds)) = self.waiting.front() {
            let fds: Vec<_> = fds.iter().map(|f| f.as_fd()).collect();
            let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
            let mut extra = SendAncillaryBuffer::new(&mut space);
            if !fds.is_empty() {
                extra.push(SendAncillaryMessage::ScmRights(&fds));
            }
            match sendmsg(&self.fd, &[IoSlice::new(b)], &mut extra, SendFlags::NOSIGNAL | SendFlags::DONTWAIT) {
                Ok(_) => drop(self.waiting.pop_front()),
                Err(Errno::AGAIN) => return Ok(()),
                Err(Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// The next message, `None` if there is none yet, or an error once the other side is gone.
    pub fn recv<T: DeserializeOwned>(&mut self) -> Result<Option<(T, Vec<OwnedFd>)>> {
        let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
        let mut extra = RecvAncillaryBuffer::new(&mut space);
        let n = loop {
            match recvmsg(&self.fd, &mut [IoSliceMut::new(&mut self.buf)], &mut extra, RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT) {
                Ok(m) => break m.bytes,
                Err(Errno::AGAIN) => return Ok(None),
                Err(Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        };
        if n == 0 {
            bail!("closed");
        }
        let fds = extra.drain().filter_map(|m| if let RecvAncillaryMessage::ScmRights(f) = m { Some(f) } else { None }).flatten().collect();
        Ok(Some((postcard::from_bytes(&self.buf[..n])?, fds)))
    }

    /// Waits until there is something to read, or room for what waits here.
    pub fn wait(&self, ms: Option<u64>) -> Result<bool> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let flags = if self.is_behind() { PollFlags::IN | PollFlags::OUT } else { PollFlags::IN };
        let t = ms.map(|ms| Timespec { tv_sec: (ms / 1000) as _, tv_nsec: (ms % 1000 * 1_000_000) as _ });
        match poll(&mut [PollFd::new(&self.fd, flags)], t.as_ref()) {
            Ok(n) => Ok(n > 0),
            Err(Errno::INTR) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

/// Memory shared between a surface and Porthole.
pub struct Shared {
    at: *mut u8,
    len: usize,
}

unsafe impl Send for Shared {}

impl Shared {
    /// For the side that draws. Its size can't change any more, so the other side can read it without fear.
    pub fn create(len: usize) -> Result<(Self, OwnedFd)> {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create};
        let fd = memfd_create("porthole-layer", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?;
        ftruncate(&fd, len as u64)?;
        fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL)?;
        Ok((Self::map(&fd, len, true)?, fd))
    }

    /// For the side that reads.
    pub fn open(fd: &OwnedFd, len: usize) -> Result<Self> {
        use rustix::fs::{SealFlags, fcntl_get_seals, fstat};
        if !fcntl_get_seals(fd)?.contains(SealFlags::SHRINK) || (fstat(fd)?.st_size as usize) < len {
            bail!("a buffer is too small, or could shrink");
        }
        Self::map(fd, len, false)
    }

    fn map(fd: &OwnedFd, len: usize, write: bool) -> Result<Self> {
        use rustix::mm::{MapFlags, ProtFlags, mmap};
        let prot = if write { ProtFlags::READ | ProtFlags::WRITE } else { ProtFlags::READ };
        let at = unsafe { mmap(std::ptr::null_mut(), len.max(1), prot, MapFlags::SHARED, fd, 0)? };
        Ok(Self { at: at.cast(), len })
    }

    /// # Safety
    /// The other side must not be writing, which [`ToSurface::Done`] is for. If it does anyway, the pixels are wrong.
    pub unsafe fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.at, self.len) }
    }

    /// Only for the side that created it.
    ///
    /// # Safety
    /// Porthole must not be reading: no commit of this buffer may be waiting for [`ToSurface::Done`].
    pub unsafe fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.at, self.len) }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let _ = unsafe { rustix::mm::munmap(self.at.cast(), self.len.max(1)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_and_buffers_cross() {
        let path = std::env::temp_dir().join(format!("porthole-ipc-{}.sock", std::process::id()));
        let l = listener(&path).unwrap();
        let mut a = Conn::connect(&path, Role::Session).unwrap();
        let mut b = accept(&l).unwrap().unwrap();
        assert_eq!(b.recv::<Hello>().unwrap().unwrap().0.role, Role::Session);
        assert!(b.recv::<Hello>().unwrap().is_none());
        let (mut m, fd) = Shared::create(8).unwrap();
        unsafe { m.bytes_mut()[3] = 7 };
        a.send_with(&FromSurface::Copy("x".into()), vec![fd]).unwrap();
        let (_, fds) = b.recv::<FromSurface>().unwrap().unwrap();
        assert_eq!(unsafe { Shared::open(&fds[0], 8).unwrap().bytes()[3] }, 7);
        assert!(Shared::open(&fds[0], 9).is_err());
        // A reader that sleeps doesn't block the writer, and nothing is lost.
        for i in 0..3000 {
            a.send(&FromSurface::Copy(format!("{i:0200}"))).unwrap();
        }
        assert!(a.is_behind());
        for i in 0..3000 {
            a.flush().unwrap();
            let (FromSurface::Copy(s), _) = b.recv().unwrap().unwrap() else { panic!() };
            assert_eq!(s, format!("{i:0200}"));
        }
        drop(a);
        assert!(b.recv::<Hello>().is_err());
        std::fs::remove_file(path).unwrap();
    }
}
