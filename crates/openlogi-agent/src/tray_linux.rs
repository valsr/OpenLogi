//! The agent's Linux tray icon — a freedesktop `StatusNotifierItem` (SNI).
//!
//! Mirrors the macOS menu-bar item ([`crate::tray`]) and the Windows
//! notification-area icon ([`crate::tray_windows`]): the always-on agent hosts
//! the tray, the GUI is on-demand. Without it the app has no visible presence
//! at all once the GUI window is closed — the agent keeps working, but the
//! user has no way to tell, or to get the window back (#347).
//!
//! SNI over D-Bus, not the old XEmbed system-tray protocol: it is what every
//! current panel consumes (Plasma, Xfce, Cinnamon, Budgie, waybar and the
//! other wlroots bars) and the only option that works under Wayland at all.
//! GNOME ships no host of its own — there the icon appears once the user has
//! the AppIndicator extension. When no watcher is on the bus we stay resident
//! and register as soon as one shows up, which also covers the ordering the
//! systemd user unit can hit (agent up before the panel) and a shell restart.
//!
//! The menu matches the Windows one, and for the same reason: Settings /
//! About / Check-for-Updates reach the GUI through `openlogi://` deeplinks,
//! which only macOS routes to a *running* app — so just "Show Main Window"
//! (also the left-click action) and "Quit OpenLogi". Show launches the
//! sibling `openlogi-gui`; unlike Windows it cannot raise an already-running
//! one (no client on Linux may steal focus — the compositor decides), but the
//! GUI quits with its last window, so "running" already means "window open".
//! Quit terminates the GUI first — a surviving GUI's IPC retry loop would
//! immediately respawn the agent we are quitting — then exits.
//!
//! Everything runs on ksni's own D-Bus thread; the agent's tokio runtime and
//! its device I/O never wait on the panel.

use std::process::Command;
use std::sync::LazyLock;

use ksni::blocking::{Handle, TrayMethods as _};
use ksni::menu::StandardItem;
use ksni::{Icon, MenuItem, OfflineReason, ToolTip, Tray};
use sysinfo::{Pid, Process, ProcessesToUpdate, Signal, System};
use tracing::{info, warn};

/// The SNI item id, and the icon name our packages install into the hicolor
/// theme (`/usr/share/icons/hicolor/512x512/apps/openlogi.png`).
const ITEM_ID: &str = "openlogi";
/// Human-readable item title, shown by panels that label their tray entries.
const TITLE: &str = "OpenLogi";
/// The GUI binary, installed next to the agent (`/usr/bin`, or the cargo
/// target dir in a dev run).
const GUI_BINARY: &str = "openlogi-gui";

/// The tray item. Stateless: every menu action is a one-shot process
/// operation, so there is nothing for the host to read back.
pub struct AgentTray;

impl Tray for AgentTray {
    fn id(&self) -> String {
        ITEM_ID.to_owned()
    }

    fn title(&self) -> String {
        TITLE.to_owned()
    }

    /// Prefer the themed app icon, which packaged installs put in hicolor, so
    /// the panel renders it at whatever size and scale it wants.
    fn icon_name(&self) -> String {
        ITEM_ID.to_owned()
    }

    /// Fallback for runs where the theme has no `openlogi` icon — a dev build
    /// or an unpackaged copy. Per the SNI spec hosts take the name when they
    /// can resolve it and this pixmap when they cannot.
    fn icon_pixmap(&self) -> Vec<Icon> {
        embedded_glyph()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: TITLE.to_owned(),
            ..ToolTip::default()
        }
    }

    /// Left click, matching the Windows icon's `WM_LBUTTONUP`.
    fn activate(&mut self, _x: i32, _y: i32) {
        show_main_window();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Show Main Window".to_owned(),
                activate: Box::new(|_: &mut Self| show_main_window()),
                ..StandardItem::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit OpenLogi".to_owned(),
                icon_name: "application-exit".to_owned(),
                activate: Box::new(|_: &mut Self| quit()),
                ..StandardItem::default()
            }
            .into(),
        ]
    }

    fn watcher_online(&self) {
        info!("tray — StatusNotifierWatcher back online; icon re-registered");
    }

    /// Keep the service alive (`true`) whenever the watcher goes away: on
    /// GNOME-on-Xorg a shell restart drops it for a moment, and at login the
    /// agent can beat the panel onto the bus. Returning `false` here would
    /// make that ordering permanently fatal to the icon.
    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        warn!(
            ?reason,
            "tray — no StatusNotifierWatcher on the bus; waiting for one \
             (GNOME needs the AppIndicator extension)"
        );
        true
    }
}

/// Install the tray icon, returning the handle that owns ksni's service
/// thread. No-op (returns `None`) when the user disabled the menu-bar/tray
/// preference — the same `show_in_menu_bar` setting macOS and Windows honor,
/// which likewise takes effect on the agent's next launch.
///
/// **The returned handle must stay alive for the agent's lifetime.** Dropping
/// it closes ksni's control channel, whose service loop then busy-spins on the
/// closed receiver instead of parking. `main` binds it for the whole run.
///
/// Failures are logged, never fatal — the agent's real work (hook, HID++,
/// IPC) must not die because a panel icon couldn't be installed.
pub fn install(show_in_tray: bool) -> Option<Handle<AgentTray>> {
    if !show_in_tray {
        info!("tray icon disabled by preference — agent stays invisible");
        return None;
    }
    match AgentTray.assume_sni_available(true).spawn() {
        Ok(handle) => {
            info!("tray icon installed");
            Some(handle)
        }
        Err(e) => {
            warn!(error = %e, "could not install the tray icon");
            None
        }
    }
}

/// Open the main window: launch the GUI when none is running. A running GUI
/// already has a window (it quits with its last one), and no Linux client can
/// raise another's window on demand, so leave that to the user's compositor
/// rather than spawning a duplicate that would exit on the `openlogi.lock`
/// singleton without ever painting.
fn show_main_window() {
    if gui_pids().is_empty() {
        spawn_gui();
    } else {
        info!("tray Show — the GUI is already running; leaving focus to the compositor");
    }
}

/// Launch the GUI binary sitting next to the agent, falling back to `PATH`
/// (a split install where the two landed in different bindirs).
fn spawn_gui() {
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(GUI_BINARY)))
        .filter(|path| path.exists());
    let gui = sibling.unwrap_or_else(|| GUI_BINARY.into());
    match Command::new(&gui).spawn() {
        Ok(mut child) => {
            info!(path = %gui.display(), "tray — launched the GUI");
            // Reap it when it exits. The agent outlives many GUI launches, and
            // an unwaited child stays a zombie for as long as we run.
            if let Err(e) = std::thread::Builder::new()
                .name("openlogi-gui-reaper".into())
                .spawn(move || {
                    let _ = child.wait();
                })
            {
                warn!(error = %e, "could not spawn the GUI reaper thread — the exited GUI will linger as a zombie");
            }
        }
        Err(e) => warn!(error = %e, path = %gui.display(), "tray — could not launch the GUI"),
    }
}

/// Quit the whole app: GUI first (its IPC retry loop would otherwise respawn
/// the agent we are about to exit), then the agent. The icon disappears with
/// the process — closing the D-Bus connection is what tells the panel. The GUI
/// holds no unsaved state (config writes are immediate), but ask it to exit
/// with `SIGTERM` before resorting to `SIGKILL`.
fn quit() -> ! {
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::All, true);
    for pid in gui_pids() {
        let Some(process) = system.process(Pid::from_u32(pid)) else {
            continue;
        };
        let terminated = process
            .kill_with(Signal::Term)
            .unwrap_or_else(|| process.kill());
        if terminated {
            info!(pid, "tray Quit — terminated the GUI");
        } else {
            warn!(pid, "tray Quit — could not terminate the GUI");
        }
    }
    info!("tray Quit — exiting agent");
    std::process::exit(0);
}

/// PIDs of this user's running GUI processes.
///
/// The same-user filter matters more here than on Windows: every user's
/// processes are visible in `/proc`, and another session's GUI is neither ours
/// to quit nor the one talking to this agent.
fn gui_pids() -> Vec<u32> {
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::All, true);
    let own_user = system
        .process(Pid::from_u32(std::process::id()))
        .and_then(Process::user_id);
    system
        .processes()
        .values()
        .filter(|p| {
            is_gui_process_name(&p.name().to_string_lossy())
                && (own_user.is_none() || p.user_id() == own_user)
        })
        .map(|p| p.pid().as_u32())
        .collect()
}

/// Whether a process image name is the GUI binary.
///
/// Exact match, case-sensitively: `openlogi` is the CLI and `openlogi-agent`
/// is us, and both sit in the same directory as the GUI.
fn is_gui_process_name(name: &str) -> bool {
    name == GUI_BINARY
}

/// The embedded monochrome glyph as a one-entry SNI pixmap list, decoded once.
/// White, because a Linux panel is dark far more often than not — and a
/// packaged install resolves [`Tray::icon_name`] to the full-color app icon
/// before this fallback is ever consulted.
fn embedded_glyph() -> Vec<Icon> {
    static GLYPH: LazyLock<Option<(i32, i32, Vec<u8>)>> = LazyLock::new(|| {
        decode_argb32(include_bytes!("../assets/tray-icon-white@2x.png"))
            .inspect_err(|e| warn!(error = %e, "embedded tray glyph could not be decoded"))
            .ok()
    });
    GLYPH
        .as_ref()
        .map_or_else(Vec::new, |(width, height, data)| {
            vec![Icon {
                width: *width,
                height: *height,
                data: data.clone(),
            }]
        })
}

/// Failure decoding an embedded PNG into an SNI pixmap. Only reachable by
/// replacing the asset with something the code doesn't handle, which the
/// round-trip test below guards.
#[derive(Debug, thiserror::Error)]
enum GlyphError {
    /// The PNG itself is malformed.
    #[error("malformed PNG")]
    Png(#[from] png::DecodingError),
    /// Not the 8-bit RGBA the conversion below assumes.
    #[error("expected an 8-bit RGBA PNG, got {color_type:?} at {bit_depth:?}")]
    Format {
        /// The color type the decoder reported.
        color_type: png::ColorType,
        /// The bit depth the decoder reported.
        bit_depth: png::BitDepth,
    },
    /// Dimensions past `i32::MAX`, which the D-Bus pixmap type cannot carry.
    #[error("image is too large for an SNI pixmap: {width}x{height}")]
    TooLarge {
        /// Decoded pixel width.
        width: u32,
        /// Decoded pixel height.
        height: u32,
    },
}

/// Decode an 8-bit RGBA PNG into `(width, height, ARGB32 bytes)`.
///
/// SNI pixmaps are ARGB32 in network byte order — alpha first, then R, G, B —
/// so the decoder's RGBA rows are rotated one byte per pixel. Alpha stays
/// straight (un-premultiplied), which is what the spec's consumers expect.
fn decode_argb32(png_bytes: &[u8]) -> Result<(i32, i32, Vec<u8>), GlyphError> {
    let mut reader = png::Decoder::new(png_bytes).read_info()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf)?;
    if (info.color_type, info.bit_depth) != (png::ColorType::Rgba, png::BitDepth::Eight) {
        return Err(GlyphError::Format {
            color_type: info.color_type,
            bit_depth: info.bit_depth,
        });
    }
    let (Ok(width), Ok(height)) = (i32::try_from(info.width), i32::try_from(info.height)) else {
        return Err(GlyphError::TooLarge {
            width: info.width,
            height: info.height,
        });
    };
    let argb = buf[..info.buffer_size()]
        .chunks_exact(4)
        .flat_map(|px| [px[3], px[0], px[1], px[2]])
        .collect();
    Ok((width, height, argb))
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "expect/unwrap are idiomatic in tests")]
mod tests {
    use super::{AgentTray, GlyphError, decode_argb32, embedded_glyph, is_gui_process_name};
    use ksni::{MenuItem, Tray as _};

    #[test]
    fn neither_the_cli_nor_the_agent_is_the_gui() {
        assert!(is_gui_process_name("openlogi-gui"));
        assert!(!is_gui_process_name("openlogi")); // the CLI
        assert!(!is_gui_process_name("openlogi-agent")); // us
        assert!(!is_gui_process_name("OpenLogi-GUI")); // /proc reports the real name
    }

    /// Encode a known RGBA image, decode it back, and check the channels land
    /// in SNI's alpha-first order rather than the decoder's RGBA order.
    #[test]
    fn rgba_is_rotated_into_argb32() {
        let pixels: [u8; 8] = [0x11, 0x22, 0x33, 0x44, 0xAA, 0xBB, 0xCC, 0x00];
        let mut png_bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut png_bytes, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header should be writable");
        writer
            .write_image_data(&pixels)
            .expect("2x1 RGBA data should be writable");
        drop(writer);

        let (width, height, argb) = decode_argb32(&png_bytes).expect("round trip should decode");
        assert_eq!((width, height), (2, 1));
        assert_eq!(argb, vec![0x44, 0x11, 0x22, 0x33, 0x00, 0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn a_greyscale_png_is_rejected_rather_than_mis_rotated() {
        let mut png_bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut png_bytes, 1, 1);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header should be writable");
        writer
            .write_image_data(&[0x7F])
            .expect("1x1 grey data should be writable");
        drop(writer);

        assert!(matches!(
            decode_argb32(&png_bytes),
            Err(GlyphError::Format { .. })
        ));
    }

    #[test]
    fn the_embedded_glyph_decodes_to_a_square_argb32_pixmap() {
        let icons = embedded_glyph();
        let [icon] = icons.as_slice() else {
            panic!("the embedded glyph should decode to exactly one pixmap");
        };
        assert_eq!(icon.width, icon.height);
        assert_eq!(
            icon.data.len(),
            (icon.width * icon.height * 4)
                .try_into()
                .unwrap_or(usize::MAX)
        );
        // A monochrome glyph on a transparent field: the top-left pixel is
        // fully transparent, so the alpha-first rotation puts a zero first.
        assert_eq!(icon.data[0], 0);
        // …and something is actually drawn.
        assert!(icon.data.chunks_exact(4).any(|px| px[0] != 0));
    }

    /// The Linux menu deliberately mirrors the Windows one; a change to either
    /// should be a deliberate change to both.
    #[test]
    fn the_menu_is_show_separator_quit() {
        let menu = AgentTray.menu();
        let labels: Vec<Option<&str>> = menu
            .iter()
            .map(|item| match item {
                MenuItem::Standard(std) => Some(std.label.as_str()),
                MenuItem::Separator => None,
                _ => panic!("the tray menu should only hold standard items and separators"),
            })
            .collect();
        assert_eq!(
            labels,
            vec![Some("Show Main Window"), None, Some("Quit OpenLogi")]
        );
    }
}
