//! Connections of the session, of surfaces and of tests.

use std::{collections::BTreeMap, path::Path};

use anyhow::{Result, bail};
use porthole_ipc::{Conn, Event, FromSession, FromSurface, FromTest, Hello, Role, ToSession, ToSurface, ToTest, VERSION, accept, listener};
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction, RegistrationToken, generic::Generic};

use crate::{state::Porthole, surface::Surface};

enum Kind {
    New,
    Session,
    Surface,
    Test,
}

struct Peer {
    conn: Conn,
    kind: Kind,
    token: RegistrationToken,
}

pub struct Server {
    peers: BTreeMap<u64, Peer>,
    next: u64,
    test: bool,
    /// Peers that broke while something was sent to them.
    broken: Vec<u64>,
}

impl Server {
    pub fn new(handle: &LoopHandle<'static, Porthole>, path: &Path, test: bool) -> Result<Self> {
        let l = listener(path)?;
        handle
            .insert_source(Generic::new(l, Interest::READ, Mode::Level), |_, l, p| {
                while let Ok(Some(conn)) = accept(&**l) {
                    p.joined(conn);
                }
                Ok(PostAction::Continue)
            })
            .map_err(|e| e.error)?;
        Ok(Self { peers: BTreeMap::new(), next: 1, test, broken: vec![] })
    }

    fn send(&mut self, id: u64, m: &impl serde::Serialize) {
        let Some(p) = self.peers.get_mut(&id) else { return };
        if let Err(e) = p.conn.send(m) {
            tracing::warn!("peer {id}: {e:#}");
            self.broken.push(id);
        }
    }

    pub fn to_surface(&mut self, id: u64, m: &ToSurface) {
        self.send(id, m);
    }

    pub fn to_session(&mut self, m: &ToSession) {
        if let Some(id) = self.peers.iter().find(|p| matches!(p.1.kind, Kind::Session)).map(|p| *p.0) {
            self.send(id, m);
        }
    }

    pub fn to_test(&mut self, id: u64, m: &ToTest) {
        self.send(id, m);
    }

    /// Sends what waits. Returns whether some of it still does.
    pub fn flush(&mut self) -> bool {
        let mut behind = false;
        for (id, p) in &mut self.peers {
            if p.conn.is_behind() && p.conn.flush().is_err() {
                self.broken.push(*id);
            }
            behind |= p.conn.is_behind();
        }
        behind
    }
}

impl Porthole {
    fn joined(&mut self, conn: Conn) {
        use std::os::fd::AsFd;
        let id = self.server.next;
        self.server.next += 1;
        let Ok(fd) = conn.as_fd().try_clone_to_owned() else { return };
        let source = Generic::new(fd, Interest::READ, Mode::Level);
        let token = self.handle.insert_source(source, move |_, _, p: &mut Porthole| {
            // A bounded number, so a chatty surface can't keep the screen from being drawn.
            for _ in 0..64 {
                match p.hear(id) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => {
                        tracing::debug!("peer {id} left: {e:#}");
                        p.left(id);
                        break;
                    }
                }
            }
            Ok(PostAction::Continue)
        });
        match token {
            Ok(token) => drop(self.server.peers.insert(id, Peer { conn, kind: Kind::New, token })),
            Err(e) => tracing::warn!("can't listen to a peer: {}", e.error),
        }
    }

    pub fn drop_broken(&mut self) {
        for id in std::mem::take(&mut self.server.broken) {
            self.left(id);
        }
    }

    fn left(&mut self, id: u64) {
        let Some(p) = self.server.peers.remove(&id) else { return };
        self.handle.remove(p.token);
        if self.surfaces.remove(&id).is_some() {
            if self.over == Some(id) {
                self.over = None;
            }
            self.dirty = true;
        }
        if matches!(p.kind, Kind::Session) {
            self.freeze(Some("The link to the server has stopped on this PC.".into()));
        }
    }

    fn hear(&mut self, id: u64) -> Result<bool> {
        let Some(p) = self.server.peers.get_mut(&id) else { return Ok(false) };
        match p.kind {
            Kind::New => {
                let Some((h, _)) = p.conn.recv::<Hello>()? else { return Ok(false) };
                if h.version != VERSION {
                    bail!("it speaks version {} of the protocol, this is {VERSION}", h.version);
                }
                match h.role {
                    Role::Session => {
                        p.kind = Kind::Session;
                        let old: Vec<u64> = self.server.peers.iter().filter(|(k, p)| **k != id && matches!(p.kind, Kind::Session)).map(|p| *p.0).collect();
                        for o in old {
                            self.left(o);
                        }
                        self.session_joined();
                    }
                    Role::Surface { target, size } => {
                        p.kind = Kind::Surface;
                        self.surfaces.insert(id, Surface::new(target, size));
                        self.arrange();
                    }
                    Role::Test if self.server.test => p.kind = Kind::Test,
                    Role::Test => bail!("tests are not allowed here"),
                }
            }
            Kind::Session => {
                let Some((m, _)) = p.conn.recv::<FromSession>()? else { return Ok(false) };
                self.session(m);
            }
            Kind::Surface => {
                let Some((m, fds)) = p.conn.recv::<FromSurface>()? else { return Ok(false) };
                let Some(s) = self.surfaces.get_mut(&id) else { return Ok(false) };
                match m {
                    FromSurface::Commit { serial, layers, paints, removed } => {
                        s.commit(layers, paints, removed, fds)?;
                        self.dirty = true;
                        self.server.to_surface(id, &ToSurface::Done { serial });
                    }
                    FromSurface::Cursor(c) => {
                        s.cursor = c;
                        self.dirty = true;
                    }
                    FromSurface::Copy(text) => self.copy(text),
                    FromSurface::Shell { command, arg } => {
                        use porthole_ipc::Target::*;
                        if matches!(s.target, Panel | Launcher | Notices | Overlay) {
                            self.shell(&command, &arg);
                        }
                    }
                }
            }
            Kind::Test => {
                let Some((m, _)) = p.conn.recv::<FromTest>()? else { return Ok(false) };
                self.test(id, m);
            }
        }
        Ok(true)
    }

    fn test(&mut self, id: u64, m: FromTest) {
        let now = self.start.elapsed().as_millis() as u32;
        match m {
            FromTest::Move { x, y } => {
                let d = (x - self.at.0, y - self.at.1);
                self.moved_to((x, y), Some((d, d, now as u64 * 1000)), now)
            }
            FromTest::Button { button, down } => self.button(button, down, now),
            FromTest::Wheel { dy } => self.wheel(0.0, dy, true, now),
            FromTest::Key { code, down } => self.key(code, down, now),
            FromTest::Shot { path } => {
                self.shots.push((id, path));
                self.dirty = true;
                return;
            }
            FromTest::Info => {
                let i = self.info();
                return self.server.to_test(id, &i);
            }
            FromTest::ResetStats => self.stats = Default::default(),
        }
        self.server.to_test(id, &ToTest::Done);
    }

    pub fn tell_frozen_shown(&mut self) {
        if std::mem::take(&mut self.tell_frozen) {
            self.tell(Event::Frozen);
        }
    }
}
