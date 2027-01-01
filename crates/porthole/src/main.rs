//! Porthole, the compositor of Hotdesk. See `porthole --help`.

mod backend;
mod desk;
mod draw;
mod input;
mod render;
mod server;
mod state;
mod surface;
mod wayland;

use anyhow::{Result, bail};

const HELP: &str = "porthole [OPTIONS]

  --drm             use the screen and the input devices of this PC (default without a display)
  --nested          open a window on a running desktop (default with a display)
  --headless WxH    draw without a screen, 60 times a second, or as often as in 1280x720@165
  --gpu PATH        with that, let apps use this graphics card, such as /dev/dri/renderD128
  --scale N         pixels per unit (depends on how small the pixels are)
  --socket PATH     where the session and ui-hosts connect
  --test            also take test clients, which can inject input and take screenshots";

pub enum Mode {
    Drm,
    Nested,
    Headless(u32, u32, u32),
}

pub struct Options {
    pub mode: Mode,
    pub gpu: Option<std::path::PathBuf>,
    pub scale: Option<f32>,
    pub socket: std::path::PathBuf,
    pub test: bool,
}

fn options() -> Result<Option<Options>> {
    let nested = std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some();
    let mut o = Options { mode: if nested { Mode::Nested } else { Mode::Drm }, gpu: None, scale: None, socket: porthole_ipc::default_path(), test: false };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().ok_or_else(|| anyhow::anyhow!("{a} needs a value"));
        match a.as_str() {
            "--drm" => o.mode = Mode::Drm,
            "--nested" => o.mode = Mode::Nested,
            "--headless" => {
                let v = value()?;
                let (size, rate) = v.split_once('@').unwrap_or((&v, "60"));
                let (Some((Ok(w), Ok(h))), Ok(rate @ 1..=1000)) = (size.split_once('x').map(|(w, h)| (w.parse(), h.parse())), rate.parse::<u32>()) else { bail!("{v} is no size, such as 1280x720") };
                o.mode = Mode::Headless(w, h, rate * 1000);
            }
            "--gpu" => o.gpu = Some(value()?.into()),
            "--scale" => o.scale = Some(value()?.parse::<f32>()?.clamp(0.5, 4.0)),
            "--socket" => o.socket = value()?.into(),
            "--test" => o.test = true,
            "-h" | "--help" => return Ok(None),
            _ => bail!("unknown option {a}\n\n{HELP}"),
        }
    }
    Ok(Some(o))
}

fn main() -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,smithay=warn".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
    match options()? {
        Some(o) => backend::run(o),
        None => {
            println!("{HELP}");
            Ok(())
        }
    }
}
