//! Terminal front end, Elm-style: one [`app::App`], a pure
//! [`app::update`], a read-only [`view::draw`]. This module is the impure
//! shell around them: the terminal, the event sources, and the effects the
//! update asks for, run against the [`Controller`] and answered as messages.
//!
//! It talks only to the controller, and never writes to stdout/stderr
//! except through the terminal it owns (tracing goes to a file in TUI mode).

mod app;
#[cfg(test)]
mod fixtures;
mod keys;
mod text;
mod theme;
mod view;

use std::io::{self, Stdout, stdout};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use anyhow::bail;
use crossterm::cursor::{Hide, Show};
use crossterm::event::{Event, EventStream, KeyEventKind};
use crossterm::execute;
use crossterm::style::Print;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;

use crate::controller::Controller;
use crate::model::{Command, DeviceSelector, Host, ObjectId, ServerId};

use app::{App, Effect, Msg, update};
use theme::Theme;

/// Writes still running at quit get this long to land: a volume let go of
/// just before `q` should still reach the device.
const DRAIN_WRITES: Duration = Duration::from_secs(2);

/// Wheel notches arrive as ↑/↓ in the alternate screen ("alternate scroll",
/// DECSET 1007; most terminals do it by default, xterm needs asking). That
/// gives the list a scroll wheel without capturing the mouse, so selecting
/// text to copy (the web URL) keeps working.
const ALT_SCROLL_ON: &str = "\x1b[?1007h";
const ALT_SCROLL_OFF: &str = "\x1b[?1007l";

/// The terminal is ours: raw mode and the alternate screen are on.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Some thread panicked; its message is on the restored screen.
static PANICKED: AtomicBool = AtomicBool::new(false);
/// Held while a frame is written, so a panic on another thread can't put
/// the screen back halfway through one and get painted over.
static DRAWING: Mutex<()> = Mutex::new(());
/// How long the panic hook waits for a frame in progress. A panic inside
/// the draw holds the lock on the panicking thread itself.
const FRAME_WAIT: Duration = Duration::from_millis(200);

pub async fn run(ctrl: Controller) -> anyhow::Result<()> {
    let theme = Theme::from_env();
    let (guard, mut terminal) = enter()?;
    let result = event_loop(&mut terminal, ctrl, theme).await;
    // Restore before main reports an error, so it lands on a sane screen.
    drop(terminal);
    drop(guard);
    result
}

/// Puts the terminal back however the TUI ends: return, `?`, or unwind.
struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        restore();
    }
}

fn restore() {
    if ACTIVE.swap(false, Ordering::SeqCst) {
        // Raw mode first: it has more side effects than the screen switch.
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), Print(ALT_SCROLL_OFF), Show, LeaveAlternateScreen);
    }
}

/// A panic anywhere (a controller task included) restores the terminal
/// before its message prints; the loop sees `PANICKED` and stops drawing.
/// The message also goes to the log, the one place it outlives the screen.
/// A tag parser's panic is caught where it happens (a hostile file in the
/// library is an unreadable file, not a crash): it is only logged, and the
/// screen stays as it is.
fn install_panic_hook() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if crate::library::panic_is_contained() {
                tracing::warn!("tag parser panicked (caught): {info}");
                return;
            }
            tracing::error!("panic: {info}");
            PANICKED.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + FRAME_WAIT;
            // Kept until the message is out: no frame lands on top of it.
            let _frame = loop {
                match DRAWING.try_lock() {
                    Ok(frame) => break Some(frame),
                    Err(TryLockError::Poisoned(p)) => break Some(p.into_inner()),
                    Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(TryLockError::WouldBlock) => break None,
                }
            };
            restore();
            prev(info);
        }));
    });
}

fn enter() -> io::Result<(Restore, Terminal<CrosstermBackend<Stdout>>)> {
    install_panic_hook();
    enable_raw_mode()?;
    ACTIVE.store(true, Ordering::SeqCst);
    // From here every early return drops the guard and restores.
    let guard = Restore;
    execute!(stdout(), EnterAlternateScreen, Hide, Print(ALT_SCROLL_ON))?;
    let terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    Ok((guard, terminal))
}

/// Device writes, run one at a time in the order asked: "pause, then next"
/// must not arrive as "next, then pause". Player writes are pinned to the
/// device the screen showed: the controller sends nothing if another one
/// is connected by the time they run.
enum Write {
    Command {
        device: Host,
        cmd: Command,
    },
    Play {
        device: Host,
        server: ServerId,
        id: ObjectId,
    },
    Select(Host),
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    ctrl: Controller,
    theme: Theme,
) -> anyhow::Result<()> {
    let (done_tx, done) = mpsc::unbounded_channel::<Msg>();
    let (write_tx, writes) = mpsc::unbounded_channel::<Write>();
    let writer = tokio::spawn(write_loop(ctrl.clone(), writes, done_tx.clone()));
    let result = drive(terminal, &ctrl, theme, &done_tx, done, &write_tx).await;
    // However the loop ended (`q`, a signal, or an error), writes already
    // queued, a volume let go of just before included, get to land.
    drop(write_tx);
    let _ = tokio::time::timeout(DRAIN_WRITES, writer).await;
    result
}

/// Draw, wait for something to happen, update, run its effects; until
/// `q`, a terminating signal, or an error.
async fn drive(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    ctrl: &Controller,
    theme: Theme,
    done_tx: &mpsc::UnboundedSender<Msg>,
    mut done: mpsc::UnboundedReceiver<Msg>,
    write_tx: &mpsc::UnboundedSender<Write>,
) -> anyhow::Result<()> {
    let mut snapshots = ctrl.subscribe();
    let mut events = EventStream::new();
    let mut terminate = Terminate::new();

    let first = snapshots.borrow_and_update().clone();
    let (mut app, fx) = App::new(first, theme, Instant::now());
    let mut flow = run_effects(fx, ctrl, done_tx, write_tx);

    while flow.is_continue() {
        let rows = draw(terminal, &app)?;
        if usize::from(rows) != app.list_rows() {
            // A resize: paging and scrolling need the new height. Its update
            // also runs whatever came due meanwhile (a volume to send).
            let fx = update(&mut app, Msg::ListRows(rows), Instant::now());
            flow = run_effects(fx, ctrl, done_tx, write_tx);
            if flow.is_break() {
                break;
            }
            draw(terminal, &app)?;
        }

        let msg = tokio::select! {
            event = events.next() => match event {
                Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => Msg::Key(key),
                // Redraw at the new size.
                Some(Ok(Event::Resize(..))) => Msg::Tick,
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(e.into()),
                None => break,
            },
            changed = snapshots.changed() => match changed {
                Ok(()) => Msg::Snapshot(Box::new(snapshots.borrow_and_update().clone())),
                Err(_) => bail!("the controller stopped"),
            },
            Some(msg) = done.recv() => msg,
            () = tokio::time::sleep(app.next_wake()) => Msg::Tick,
            () = terminate.recv() => break,
        };
        let fx = update(&mut app, msg, Instant::now());
        flow = run_effects(fx, ctrl, done_tx, write_tx);
    }
    Ok(())
}

/// One frame, unless a panic has handed the screen back to the shell.
fn draw(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &App) -> anyhow::Result<u16> {
    let _frame = DRAWING.lock().unwrap_or_else(PoisonError::into_inner);
    if PANICKED.load(Ordering::SeqCst) {
        bail!("nems panicked (see above)");
    }
    let mut rows = 0;
    terminal.draw(|f| rows = view::draw(f, app))?;
    Ok(rows)
}

/// Start what `update` asked for. Reads run side by side; writes queue.
fn run_effects(
    fx: Vec<Effect>,
    ctrl: &Controller,
    done: &mpsc::UnboundedSender<Msg>,
    writes: &mpsc::UnboundedSender<Write>,
) -> ControlFlow<()> {
    for effect in fx {
        let write = match effect {
            Effect::Quit => return ControlFlow::Break(()),
            Effect::Command { device, cmd } => Write::Command { device, cmd },
            Effect::Play { device, server, id } => Write::Play { device, server, id },
            Effect::SelectDevice(host) => Write::Select(host),
            Effect::Browse { server, id } => {
                read(ctrl, done, |c| async move {
                    let result = c.browse(&server, &id).await.map_err(|e| e.to_string());
                    Msg::Browsed { server, id, result }
                });
                continue;
            }
            Effect::LoadServers { device } => {
                read(ctrl, done, |c| async move {
                    let list = c.servers().await;
                    Msg::Servers { device, list }
                });
                continue;
            }
            Effect::LoadPresets(host) => {
                read(ctrl, done, |c| async move {
                    let result = c.presets().await.map_err(|e| e.to_string());
                    Msg::Presets { host, result }
                });
                continue;
            }
            Effect::OpenWeb(url) => {
                let done = done.clone();
                tokio::spawn(async move {
                    let ok = open_browser(&url).await;
                    let _ = done.send(Msg::WebOpened { url, ok });
                });
                continue;
            }
            Effect::LoadDevices => {
                read(
                    ctrl,
                    done,
                    |c| async move { Msg::Devices(c.devices().await) },
                );
                continue;
            }
        };
        // The writer only stops when we drop the sender.
        let _ = writes.send(write);
    }
    ControlFlow::Continue(())
}

/// Run the platform's opener with the terminal untouched: the TUI owns it,
/// and openers and browsers print. Waits for the exit so none is left a
/// zombie.
async fn open_browser(url: &str) -> bool {
    use std::process::Stdio;
    let mut cmd = if cfg!(target_os = "macos") {
        tokio::process::Command::new("open")
    } else if cfg!(windows) {
        let mut c = tokio::process::Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    } else {
        tokio::process::Command::new("xdg-open")
    };
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // When no browser is running yet, xdg-open becomes the browser's parent.
    // In our process group it would share the terminal's fate: closing the
    // terminal after quitting nems would hang up the browser too.
    #[cfg(unix)]
    cmd.process_group(0);
    match cmd.status().await {
        Ok(status) => status.success(),
        Err(_) => false,
    }
}

fn read<F, Fut>(ctrl: &Controller, done: &mpsc::UnboundedSender<Msg>, work: F)
where
    F: FnOnce(Controller) -> Fut,
    Fut: Future<Output = Msg> + Send + 'static,
{
    let done = done.clone();
    let fut = work(ctrl.clone());
    tokio::spawn(async move {
        // Closed only as the TUI exits; nobody is left to tell.
        let _ = done.send(fut.await);
    });
}

/// A terminating signal from outside — `kill` (SIGTERM), `kill -INT`, a
/// closed terminal or ssh session (SIGHUP), SIGQUIT — ends the TUI the way
/// `q` does: queued writes drain and the terminal is put back rather than
/// left raw, as the default action of any of them would leave it. (Ctrl-C
/// typed here is a key in raw mode, not a signal.)
struct Terminate(#[cfg(unix)] Vec<tokio::signal::unix::Signal>);

impl Terminate {
    fn new() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let kinds = [
                SignalKind::terminate(),
                SignalKind::interrupt(),
                SignalKind::hangup(),
                SignalKind::quit(),
            ];
            // One that can't be registered keeps its default action.
            Self(kinds.into_iter().filter_map(|k| signal(k).ok()).collect())
        }
        #[cfg(not(unix))]
        Self()
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        if !self.0.is_empty() {
            let any = self.0.iter_mut().map(|sig| Box::pin(sig.recv()));
            futures_util::future::select_all(any).await;
            return;
        }
        std::future::pending::<()>().await
    }
}

async fn write_loop(
    ctrl: Controller,
    mut writes: mpsc::UnboundedReceiver<Write>,
    done: mpsc::UnboundedSender<Msg>,
) {
    let err = |e: crate::ControlError| e.to_string();
    while let Some(write) = writes.recv().await {
        let msg = match write {
            Write::Command { device, cmd } => {
                let result = ctrl.command_on(&device, cmd).await.map_err(err);
                Msg::Commanded {
                    device,
                    cmd,
                    result,
                }
            }
            Write::Play { device, server, id } => {
                let result = ctrl.play_on(&device, &server, &id).await.map_err(err);
                Msg::Played { id, result }
            }
            Write::Select(host) => {
                let result = ctrl
                    .select_device(&DeviceSelector::from(&host))
                    .await
                    .map_err(err);
                Msg::Selected { host, result }
            }
        };
        let _ = done.send(msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::{Config, Discovery};

    /// The writes run one at a time in the order asked. A slow select (its
    /// device accepts and never answers) is followed by a command that the
    /// controller refuses at once; run concurrently, that instant answer
    /// would come first.
    #[tokio::test]
    async fn writes_are_answered_in_the_order_they_were_asked() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = silent.local_addr().unwrap();
        // Accepts and holds the connections open without a word.
        let held = tokio::spawn(async move {
            let mut kept = Vec::new();
            while let Ok((conn, _)) = silent.accept().await {
                kept.push(conn);
            }
        });
        let ctrl = Controller::new(Config {
            discovery: Discovery::Off,
            wiim_timeout: Duration::from_millis(200),
            ..Config::default()
        });
        let (done_tx, mut done) = mpsc::unbounded_channel::<Msg>();
        let (write_tx, writes) = mpsc::unbounded_channel::<Write>();
        let writer = tokio::spawn(write_loop(ctrl, writes, done_tx));

        let host = Host::from(addr);
        write_tx.send(Write::Select(host.clone())).unwrap();
        write_tx
            .send(Write::Command {
                device: host.clone(),
                cmd: Command::Pause,
            })
            .unwrap();
        // Queued behind them, then the sender goes: it must still drain.
        write_tx
            .send(Write::Command {
                device: host.clone(),
                cmd: Command::Play,
            })
            .unwrap();
        drop(write_tx);

        let first = done.recv().await.expect("the select's answer");
        assert!(
            matches!(&first, Msg::Selected { host: h, result: Err(_) } if *h == host),
            "{first:?}"
        );
        let second = done.recv().await.expect("the pause's answer");
        assert!(
            matches!(
                &second,
                Msg::Commanded {
                    cmd: Command::Pause,
                    ..
                }
            ),
            "{second:?}"
        );
        let third = done.recv().await.expect("the queued play's answer");
        assert!(
            matches!(
                &third,
                Msg::Commanded {
                    cmd: Command::Play,
                    ..
                }
            ),
            "{third:?}"
        );
        tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("the loop ends once the sender is gone")
            .unwrap();
        assert!(done.recv().await.is_none());
        held.abort();
    }
}
