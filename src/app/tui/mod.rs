//! Terminal user interface.

mod app_network;
mod battery;
mod bluetooth;
mod boxes;
mod compute;
mod cooling;
mod cooling_layout;
mod disk;
mod fan_clock;
mod fan_images;
mod fan_protocol;
mod fan_raster;
mod fan_replies;
mod fan_text;
mod help;
mod info;
mod info_worker;
mod kill;
mod layout;
mod memory;
mod network;
mod panels;
mod proc_view;
mod store;
mod theme;
mod widgets;

use std::io::{self, Stdout, Write, stdout};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, mpsc};
use std::thread;
#[cfg(test)]
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cooling::{Cooling, Placement};
use fan_clock::FrameClock;
use fan_images::FanImages;
use fan_protocol::{Capabilities, PendingQueries};
use info::Info;
use kill::Kill;
use layout::LayoutPlan;
#[cfg(test)]
use macmon::TemperatureReading;
use macmon::{DiskMetric, MemoryActivity, Metrics, NetworkMetric, SocInfo, ThermalState};
use panels::{Panel, PanelState, Temperatures};
use proc_view::ProcView;
use ratatui::crossterm::event::{
  self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture, KeyCode,
  KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::{ExecutableCommand, cursor, terminal};
use ratatui::prelude::*;
use store::{CpuClusters, FanStore, FreqSample, FreqStore, MemoryStore, PowerStore, TempStore};

use crate::config::Config;
#[cfg(test)]
use crate::config::TUI_MIN_MS;
#[cfg(test)]
use crate::procs::ProcInfo;
use crate::source::{
  CadenceState, Client, ConnectionState, Frame as SourceFrame, ProcessDemand, ProcessState,
};

type WithError<T> = Result<T, Box<dyn std::error::Error>>;

// MARK: Term utils

/// Set while the terminal is in raw mode on the alternate screen, possibly with mouse capture.
static TERM_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Restores the terminal when dropped, so an error return can't leave it in raw mode with mouse
/// capture on. Panics restore it in the panic hook (release builds abort without unwinding).
struct TermGuard;

impl Drop for TermGuard {
  fn drop(&mut self) {
    leave_term();
  }
}

/// Raw mode, the alternate screen and focus reports (focus loss ends filter input); `run_loop`
/// turns mouse capture on while the process list is shown. Whatever happens next, the terminal is
/// restored by the guard, the panic hook or `leave_term`.
fn enter_term() -> WithError<(Terminal<CrosstermBackend<Stdout>>, TermGuard)> {
  std::panic::set_hook(Box::new(|info| {
    leave_term();
    eprintln!("{}", info);
  }));

  // set before the first change, so a failure half-way still undoes what was done
  TERM_ACTIVE.store(true, Ordering::SeqCst);
  let guard = TermGuard;
  terminal::enable_raw_mode()?;
  stdout().execute(terminal::EnterAlternateScreen)?;
  stdout().execute(EnableFocusChange)?;
  Ok((Terminal::new(CrosstermBackend::new(stdout()))?, guard))
}

/// Restores the terminal once, whichever comes first: the normal exit, an error return or a panic.
fn leave_term() {
  restore_term_once(&TERM_ACTIVE, &mut stdout().lock(), terminal::disable_raw_mode);
}

/// Closes any partial image APC and deletes owned images before restoring terminal modes, so a
/// failed image write cannot swallow the mouse/focus disable commands. Then leaves the alternate
/// screen, shows the cursor and turns raw mode off. Clears `active` and runs every step even if
/// an earlier one fails. Returns whether it ran.
fn restore_term_once(
  active: &AtomicBool,
  out: &mut impl Write,
  disable_raw_mode: impl FnOnce() -> io::Result<()>,
) -> bool {
  if !active.swap(false, Ordering::SeqCst) {
    return false;
  }

  fan_images::cleanup(out);
  let _ = out.execute(DisableMouseCapture);
  let _ = out.execute(DisableFocusChange);
  let _ = out.execute(terminal::LeaveAlternateScreen);
  let _ = out.execute(cursor::Show);
  let _ = disable_raw_mode();
  true
}

/// Turns mouse capture on or off to `want`, if it isn't already (`on`); returns the new state.
/// Panel headers, detail scrolling and the process list use capture; help releases it for links.
fn set_mouse_capture(out: &mut impl Write, on: bool, want: bool) -> io::Result<bool> {
  match (on, want) {
    (false, true) => out.execute(EnableMouseCapture).map(|_| true),
    (true, false) => out.execute(DisableMouseCapture).map(|_| false),
    _ => Ok(on),
  }
}

// MARK: Threads

enum Event {
  Source,
  SourceState(ConnectionState),
  SourceCadence(CadenceState, bool),
  #[cfg(test)]
  Update(
    Box<Metrics>,
    Vec<TemperatureReading>,
    MemoryActivity,
    Option<ThermalState>,
    Option<Vec<DiskMetric>>,
    Instant,
  ),
  /// The sampler failed: the app ends with this error.
  Failed(String),
  /// A process sample with the number of the panel showing it was started in.
  #[cfg(test)]
  Procs {
    showing: u64,
    procs: Vec<ProcInfo>,
  },
  Info(info_worker::Completion),
  Key(KeyEvent),
  Mouse(MouseEvent),
  /// The terminal window lost focus.
  FocusLost,
  /// The terminal window regained focus.
  FocusGained,
  /// A resized terminal needs fresh layout and mouse targets even without a sample.
  Resize,
  /// Completed graphics evidence from the remaining startup replies.
  Capabilities(Capabilities),
  /// Physical cell dimensions, measured independently of image protocol support.
  CellPixels((u16, u16)),
  /// Input-thread heartbeat, also used by the visible fan indicator.
  Tick,
}

/// App event of a terminal event: keys, left clicks and the wheel, focus changes, and a resize as a
/// redraw.
/// Mouse capture reports every move too; moves, drags and releases are dropped here, so they
/// don't cost a frame each.
fn input_event(event: event::Event) -> Option<Event> {
  match event {
    event::Event::Key(key) => Some(Event::Key(key)),
    event::Event::Mouse(mouse) => {
      let action = matches!(
        mouse.kind,
        MouseEventKind::Down(MouseButton::Left)
          | MouseEventKind::ScrollUp
          | MouseEventKind::ScrollDown
      );
      action.then_some(Event::Mouse(mouse))
    }
    event::Event::FocusLost => Some(Event::FocusLost),
    event::Event::FocusGained => Some(Event::FocusGained),
    event::Event::Resize(..) => Some(Event::Resize),
    _ => None,
  }
}

/// Window of the first process sample after the panel shows up, so the list fills in quickly.
#[cfg(test)]
const PROCS_WARMUP: Duration = Duration::from_millis(TUI_MIN_MS as u64);

/// ioctl dimensions also refresh font changes that leave the character grid unchanged.
fn measured_cell_pixels() -> Option<(u16, u16)> {
  let size = terminal::window_size().ok()?;
  let pixels = (size.width.checked_div(size.columns)?, size.height.checked_div(size.rows)?);
  (pixels.0 > 0 && pixels.1 > 0).then_some(pixels)
}

/// Sends input events and a `Tick` every `tick` ms; stops once the app is gone.
fn run_inputs_thread(tx: mpsc::Sender<Event>, tick: u64, mut pending: Option<PendingQueries>) {
  let tick_rate = Duration::from_millis(tick);

  thread::spawn(move || {
    let mut last_tick = Instant::now();
    let mut size = terminal::size().ok();
    let mut capabilities = pending.as_ref().and_then(PendingQueries::capabilities);
    let mut cell_pixels = pending.as_ref().and_then(PendingQueries::cell_pixels);
    let mut queried_pixels = cell_pixels;
    let mut resized = false;

    loop {
      if let Some(query) = &mut pending {
        match query.read(tick_rate) {
          Ok(events) => {
            for event in events.into_iter().filter_map(input_event) {
              if tx.send(event).is_err() {
                return;
              }
            }
          }
          Err(err) => {
            let _ = tx.send(Event::Failed(err.to_string()));
            return;
          }
        }
        let current = terminal::size().ok();
        if current != size {
          size = current;
          resized = true;
          if tx.send(Event::Resize).is_err() {
            return;
          }
        }
        let fresh = query.capabilities();
        if let Some(fresh) = fresh.filter(|fresh| Some(*fresh) != capabilities) {
          capabilities = Some(fresh);
          if tx.send(Event::Capabilities(fresh)).is_err() {
            return;
          }
        }
        if let Some(fresh) = query.cell_pixels().filter(|fresh| Some(*fresh) != queried_pixels) {
          queried_pixels = Some(fresh);
          if !resized && measured_cell_pixels().is_none() {
            cell_pixels = Some(fresh);
            if tx.send(Event::CellPixels(fresh)).is_err() {
              return;
            }
          }
        }
        if query.finished() {
          pending = None;
        }
      } else if event::poll(tick_rate).unwrap()
        && let Some(event) = input_event(event::read().unwrap())
        && tx.send(event).is_err()
      {
        return;
      }

      if let Some(fresh) = measured_cell_pixels().filter(|fresh| Some(*fresh) != cell_pixels) {
        cell_pixels = Some(fresh);
        if tx.send(Event::CellPixels(fresh)).is_err() {
          return;
        }
      }

      if last_tick.elapsed() >= tick_rate {
        if tx.send(Event::Tick).is_err() {
          return;
        }
        last_tick = Instant::now();
      }
    }
  });
}

/// Whether processes are requested, shared with the process thread. Detail folding and window
/// size do not pause collection. Hiding with `p` wakes the thread and ends the current showing.
#[derive(Debug, Default)]
struct ProcsShown {
  state: Mutex<Showing>,
  changed: Condvar,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Showing {
  /// Processes are requested (`p`), including when viewing another full panel.
  on: bool,
  /// Times the panel was shown: the number of the current showing while `on`.
  count: u64,
}

impl ProcsShown {
  /// The number of the current showing while the panel is on screen.
  fn showing(&self) -> Option<u64> {
    let state = self.state.lock().unwrap();
    state.on.then_some(state.count)
  }

  fn set(&self, on: bool) {
    let mut state = self.state.lock().unwrap();
    if state.on != on {
      *state = Showing { on, count: state.count + u64::from(on) };
      self.changed.notify_all();
    }
  }

  /// Blocks until the panel is on screen; returns the number of that showing.
  #[cfg(test)]
  fn wait_shown(&self) -> u64 {
    let state = self.changed.wait_while(self.state.lock().unwrap(), |state| !state.on);
    state.unwrap().count
  }

  /// Waits `timeout`, or less once the showing `count` ends (a hide, also with a show right
  /// after it); returns whether it goes on.
  #[cfg(test)]
  fn wait_while_shown(&self, count: u64, timeout: Duration) -> bool {
    let same = |state: &mut Showing| *state == Showing { on: true, count };
    let state = self.state.lock().unwrap();
    let (mut state, _) = self.changed.wait_timeout_while(state, timeout, same).unwrap();
    same(&mut state)
  }
}

/// Sends `Event::Procs` every `msec` while the process panel is `shown` and blocks otherwise.
/// Each showing gets a new sampler from `new_sampler`, so rates after a hide don't average over
/// the hidden time; a hide ends the wait for the next sample at once, also during a long
/// interval. Every sample carries the showing it was started in, so the app can drop one that
/// a hide (and maybe a show) overtook while it ran. Exits when the receiver is gone.
#[cfg(test)]
fn run_procs_thread<S: FnMut() -> Vec<ProcInfo>>(
  tx: mpsc::Sender<Event>,
  msec: Arc<RwLock<u32>>,
  shown: Arc<ProcsShown>,
  new_sampler: impl Fn() -> S + Send + 'static,
) -> JoinHandle<()> {
  thread::spawn(move || {
    loop {
      let showing = shown.wait_shown();

      // the first sample only sets the baseline: its CPU and power rates are zero
      let started = Instant::now();
      let mut sample = new_sampler();
      sample();
      let mut wait = PROCS_WARMUP.saturating_sub(started.elapsed());

      while shown.wait_while_shown(showing, wait) {
        let started = Instant::now();
        if tx.send(Event::Procs { showing, procs: sample() }).is_err() {
          return;
        }
        let interval = Duration::from_millis((*msec.read().unwrap()).max(TUI_MIN_MS).into());
        wait = interval.saturating_sub(started.elapsed());
      }
    }
  })
}

/// One pending source notification retains only the latest immutable frame while output is slow.
#[derive(Default)]
struct SourceSlot(Mutex<Option<Arc<SourceFrame>>>);
impl std::fmt::Debug for SourceSlot {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("SourceSlot")
  }
}
impl SourceSlot {
  fn put(&self, frame: Arc<SourceFrame>, tx: &mpsc::Sender<Event>) -> bool {
    let notify = self.0.lock().unwrap().replace(frame).is_none();
    !notify || tx.send(Event::Source).is_ok()
  }
  fn take(&self) -> Option<Arc<SourceFrame>> {
    self.0.lock().unwrap().take()
  }
}

#[derive(Debug)]
enum SourceCommand {
  Adjust(bool),
}

fn source_events(
  client: Client,
  demand: Arc<Mutex<ProcessDemand>>,
  tx: mpsc::Sender<Event>,
  commands: mpsc::Receiver<SourceCommand>,
  slot: Arc<SourceSlot>,
  mut previous: Option<(String, u64)>,
) {
  thread::spawn(move || {
    let mut requested = *demand.lock().unwrap();
    let _ = client.set_demand(requested);
    let mut status = None;
    let mut last_cadence = client.cadence();
    loop {
      let wanted = *demand.lock().unwrap();
      if requested != wanted {
        let _ = client.set_demand(wanted);
        requested = wanted;
      }
      match commands.try_recv() {
        Ok(SourceCommand::Adjust(increase)) => {
          if let Ok(cadence) = client.adjust(if increase { "increase" } else { "decrease" })
            && tx.send(Event::SourceCadence(cadence, true)).is_err()
          {
            break;
          }
        }
        Err(mpsc::TryRecvError::Disconnected) => break,
        _ => {}
      }
      let current = client.status();
      if status != Some(current) {
        status = Some(current);
        if tx.send(Event::SourceState(current)).is_err() {
          break;
        }
      }
      let key = previous.as_ref().map(|(session, sequence)| (session.as_str(), *sequence));
      match client.wait_after(key, Duration::from_millis(100)) {
        Ok(Some(frame)) => {
          previous = Some((frame.session.clone(), frame.revision));
          if !slot.put(frame, &tx) {
            break;
          }
        }
        Err(_) => {
          let _ = tx.send(Event::SourceState(ConnectionState::Incompatible));
          break;
        }
        _ => {}
      }
      let cadence = client.cadence();
      if cadence != last_cadence {
        last_cadence = cadence;
        if tx.send(Event::SourceCadence(cadence, false)).is_err() {
          break;
        }
      }
    }
  });
}

// MARK: App

#[derive(Debug, Default)]
pub struct App {
  cfg: Config,
  source_commands: Option<mpsc::Sender<SourceCommand>>,
  source_frames: Option<Arc<SourceSlot>>,
  source_state: Option<ConnectionState>,
  source_session: String,
  source_sequence: u64,
  source_sampled: Option<Instant>,
  source_process: Option<(u64, u64)>,
  source_fresh: bool,
  source_demand: Option<ProcessDemand>,
  source_requested: Option<Arc<Mutex<ProcessDemand>>>,
  process_sampled: Option<Instant>,
  process_state: Option<ProcessState>,
  process_interval_ms: u32,
  process_rendered_age: Option<u64>,
  /// Graph bars in three levels (blank, `▄`, `█`): Apple Terminal draws gaps between the eighth
  /// blocks.
  three_level_bars: bool,

  soc: SocInfo,
  mem: MemoryStore,
  memory_activity: MemoryActivity,
  thermal_state: Option<ThermalState>,
  disks: Option<Vec<DiskMetric>>,
  bluetooth: Option<crate::bluetooth::Snapshot>,
  bluetooth_received: Option<Instant>,
  bluetooth_detail: Option<usize>,
  bluetooth_rendered_age: Option<u64>,
  disk_sampled: Option<Instant>,
  battery: Option<crate::battery::Snapshot>,

  cpu_power: PowerStore,
  gpu_power: PowerStore,
  ane_power: PowerStore,
  all_power: PowerStore,
  sys_power: PowerStore,

  cpu_temp: TempStore,
  gpu_temp: TempStore,
  fans: FanStore,
  cooling: Cooling,
  capabilities: Option<Capabilities>,
  cell_pixels: Option<(u16, u16)>,
  /// A resize without pixel evidence uses bounded text cells until dimensions return.
  geometry_unknown: bool,
  /// Static widget frame, captured before the text fan overlay.
  fan_base: Buffer,
  #[cfg(test)]
  text_animation_frames: u64,
  #[cfg(test)]
  text_frame_times: Vec<Instant>,
  #[cfg(test)]
  widget_frames: u64,
  placements: Vec<Placement>,
  fan_tick: u8,
  fan_phase: bool,
  /// Set by rendering only while the fan indicator is actually on screen and uncovered.
  fan_motion_visible: bool,
  unfocused: bool,
  network: Option<Vec<NetworkMetric>>,
  network_sampled: bool,
  app_network: app_network::View,
  compute: compute::Compute,
  panels: PanelState,
  temperatures: Temperatures,

  /// CPU clusters, lowest tier first (E / P on M1–M4, E / S on M5, P / S on M5 Pro/Max, E / P / S
  /// on M6).
  clusters: CpuClusters,
  igpu_freq: FreqStore,

  /// Process panel state with the latest process list (none until the first sample with rates).
  proc_view: ProcView,
  /// Last physical frame; density changes use current settings, never stale mouse targets.
  screen_area: Rect,
  /// Whether processes are requested; folding and resizing retain the sampling session.
  procs_shown: Arc<ProcsShown>,
  /// The last window has cells; `p` remains usable when only the focused table can fit.
  procs_fit: bool,

  /// The help overlay (`?`) with its first line on screen, while it is open.
  help: Option<usize>,
  /// The info overlay (`i`) of the selected process, while it is open.
  info: Option<Info>,
  info_worker: Option<info_worker::Worker>,
  info_generation: u64,
  /// The kill popup (`k`) for the selected process.
  kill: Kill,
}

impl App {
  pub fn new() -> WithError<Self> {
    Ok(Self::from_parts(SocInfo::default(), Config::load()))
  }

  /// App for the chip `soc` with the settings `cfg`. The CPU clusters come from the chip, so the
  /// first frame already has their boxes and the chip title its core counts.
  fn from_parts(soc: SocInfo, cfg: Config) -> Self {
    let clusters = CpuClusters::from_soc(&soc);
    let proc_view = ProcView::new(cfg.proc_sort, cfg.proc_sort_desc, cfg.proc_grouped);
    let mut panels = PanelState::default();
    if !cfg.show_procs {
      panels.focus = Panel::Compute;
    }
    Self { cfg, soc, clusters, proc_view, panels, ..Default::default() }
  }

  fn source_live(&self) -> bool {
    self.source_commands.is_none()
      || (self.source_state == Some(ConnectionState::Live)
        && self.source_sampled.is_some_and(|sampled| {
          sampled.elapsed().as_millis()
            <= u128::from(self.cfg.interval()).saturating_mul(3).max(3000)
        }))
  }

  fn apply_source(&mut self, frame: &SourceFrame) {
    if self.source_session != frame.session {
      self.source_session.clone_from(&frame.session);
      self.soc = frame.soc.clone();
      self.clusters = CpuClusters::from_soc(&self.soc);
      self.compute = Default::default();
      self.igpu_freq = Default::default();
      self.cpu_power = Default::default();
      self.gpu_power = Default::default();
      self.ane_power = Default::default();
      self.all_power = Default::default();
      self.sys_power = Default::default();
      self.cpu_temp = Default::default();
      self.gpu_temp = Default::default();
      self.temperatures = Default::default();
      self.mem = Default::default();
      self.proc_view.clear();
      self.info = None;
      self.kill.close();
      self.sync_info_worker();
      self.sync_process_demand();
      self.source_process = None;
      self.source_sequence = 0;
    }
    self.source_state.get_or_insert(ConnectionState::Live);
    self.source_sampled = Some(frame.sampled);
    self.source_fresh = self.source_live();
    self.cfg.adopt_interval(frame.cadence.effective_ms);
    self.app_network.update(frame.details.app_network.clone());
    self.process_state = Some(frame.process_state);
    self.process_interval_ms = frame.process_interval_ms;
    self.process_sampled = frame.processes.as_ref().map(|processes| processes.snapshot.sampled);
    if self.source_sequence != frame.sequence {
      self.source_sequence = frame.sequence;
      self.memory_activity = frame.details.memory_activity;
      self.thermal_state = frame.details.thermal_state;
      self.disks.clone_from(&frame.details.disks);
      self.bluetooth.clone_from(&frame.details.bluetooth);
      self.bluetooth_received = Some(frame.sampled);
      self.disk_sampled = Some(frame.sampled);
      self.battery.clone_from(&frame.details.battery);
      self.temperatures.push(frame.details.temperatures.clone(), &frame.metrics.temp);
      self.update_metrics(frame.metrics.clone());
    }
    if let (Some(processes), Some(showing)) = (&frame.processes, self.procs_shown.showing())
      && self.source_process != Some((showing, processes.sequence))
    {
      self.normalize_proc_selection();
      let mut rows = processes.rows.clone();
      let mut groups = processes.snapshot.groups.clone();
      if self.soc.vm {
        rows.iter_mut().for_each(|row| row.power_w = None);
        groups.iter_mut().for_each(|group| {
          group.power_w = None;
          group.power_known = 0;
        });
      }
      self.proc_view.set_snapshot(rows, groups);
      self.normalize_proc_selection();
      self.source_process = Some((showing, processes.sequence));
      if let Some(info) = &mut self.info
        && info.update_proc(self.proc_view.procs().unwrap_or_default())
      {
        self.info_generation = self.info_generation.wrapping_add(1);
        info.request_refresh(self.info_generation);
      }
    }
    self.sync_info_worker();
  }

  fn adjust_source_interval(&mut self, increase: bool) {
    if let Some(commands) = &self.source_commands {
      let _ = commands.send(SourceCommand::Adjust(increase));
    } else if increase {
      self.cfg.inc_interval();
    } else {
      self.cfg.dec_interval();
    }
  }

  fn update_metrics(&mut self, data: Metrics) {
    self.compute.push(&data, &self.soc);
    self.cpu_power.push(data.cpu_power as f64);
    self.gpu_power.push(data.gpu_power as f64);
    self.ane_power.push(data.ane_power as f64);
    self.all_power.push(data.all_power as f64);
    self.sys_power.push(data.sys_power as f64);

    self.clusters.push(&data);
    let igpu = FreqSample::new(data.gpu_freq_mhz, data.gpu_scaled_ratio, data.gpu_active_ratio);
    self.igpu_freq.push(igpu);

    self.cpu_temp.push(data.temp.cpu_temp_avg);
    self.gpu_temp.push(data.temp.gpu_temp_avg);
    self.cooling.sync(&data.fans);
    self.fans.push(data.fans);
    self.network = data.network;
    self.network_sampled = true;
    if let Some(metrics) = &mut self.network {
      network::sort(metrics);
    }

    self.mem.push(data.memory);
  }

  fn procs_visible(&self) -> bool {
    self.procs_shown.showing().is_some()
  }

  /// Follows the process list visibility (`p` or auto-hidden). A hidden panel drops its
  /// list, so it reads "collecting…" when shown again instead of showing stale rows, and ends
  /// filter input and closes the overlays, so keys don't go to something that isn't on screen.
  fn set_procs_visible(&mut self, visible: bool) {
    self.procs_shown.set(visible);
    if !visible {
      self.proc_view.clear();
      self.info = None;
      self.kill.close();
      self.sync_info_worker();
    }
  }

  /// Stores a process sample started in the panel's `showing`. Only one of the current showing
  /// gets in: one still in flight when the panel got hidden is dropped, also when the panel is
  /// back by now, so a re-shown panel reads "collecting…" until its own first sample. In a VM no
  /// process has a power reading: process energy doesn't move there.
  #[cfg(test)]
  fn update_procs(&mut self, showing: u64, mut procs: Vec<ProcInfo>) {
    if self.soc.vm {
      procs.iter_mut().for_each(|proc| proc.power_w = None);
    }
    if self.procs_shown.showing() == Some(showing) {
      self.normalize_proc_selection();
      self.proc_view.set_procs(procs);
      self.normalize_proc_selection();
      if let Some(info) = &mut self.info
        && info.update_proc(self.proc_view.procs().unwrap_or_default())
      {
        self.info_generation = self.info_generation.wrapping_add(1);
        info.request_refresh(self.info_generation);
      }
      self.sync_info_worker();
    }
  }

  fn sync_info_worker(&self) {
    if let Some(worker) = &self.info_worker {
      let interval =
        info_worker::INTERVAL.max(Duration::from_millis(u64::from(self.cfg.interval())));
      worker.set(self.info.as_ref().and_then(Info::request), interval);
    }
  }

  fn process_demand(&self) -> ProcessDemand {
    if self.bluetooth_detail.is_some() {
      return ProcessDemand::None;
    }
    if self.info.is_some() {
      return ProcessDemand::Details;
    }
    if !self.cfg.show_procs || self.panels.fullscreen && self.panels.focus != Panel::Processes {
      return ProcessDemand::None;
    }
    if !self.unfocused
      && (self.cfg.panel_detailed(Panel::Processes as usize) || self.panels.fullscreen)
    {
      ProcessDemand::Details
    } else {
      ProcessDemand::Summary
    }
  }

  fn sync_process_demand(&mut self) {
    let demand = self.process_demand();
    if let Some(requested) = &self.source_requested
      && self.source_demand != Some(demand)
    {
      *requested.lock().unwrap() = demand;
      self.source_demand = Some(demand);
    }
  }

  fn process_status(&self) -> Option<String> {
    let state = self.process_state?;
    let age = self.process_sampled.map(|sampled| sampled.elapsed().as_secs());
    let stale = self.process_sampled.is_some_and(|sampled| {
      sampled.elapsed().as_millis()
        > u128::from(self.process_interval_ms).saturating_mul(3).max(3000)
    });
    let label = if !self.source_live() {
      "retained "
    } else {
      match state {
        ProcessState::Disabled => "paused ",
        ProcessState::Warming => "warming ",
        ProcessState::Failed => "failed ",
        ProcessState::Ready if stale => "stale ",
        ProcessState::Ready => "",
      }
    };
    let age = age.map(|age| format!("{age}s old")).unwrap_or_else(|| "waiting".into());
    Some(if self.process_interval_ms > 0 {
      format!("{label}{age} · {:.1}s", f64::from(self.process_interval_ms) / 1000.0)
    } else {
      format!("{label}{age}")
    })
  }

  /// Applies one event. Returns `Break` when the app should quit. Keys can change the interval,
  /// which `msec` hands on to the sampling threads.
  fn handle_event(&mut self, event: Event, msec: &RwLock<u32>) -> ControlFlow<()> {
    let flow = match event {
      Event::Source => {
        if let Some(frame) = self.source_frames.as_ref().and_then(|slot| slot.take()) {
          self.apply_source(&frame);
        }
        return ControlFlow::Continue(());
      }
      Event::SourceState(state) => {
        self.source_state = Some(state);
        if state != ConnectionState::Live {
          self.kill.close();
        }
        return ControlFlow::Continue(());
      }
      Event::SourceCadence(cadence, save) => {
        if save {
          self.cfg.save_interval(cadence.requested_ms);
        }
        self.cfg.adopt_interval(cadence.effective_ms);
        self.sync_info_worker();
        return ControlFlow::Continue(());
      }
      Event::Key(key) => self.handle_key(key),
      Event::Mouse(mouse) => {
        self.handle_mouse(mouse);
        self.sync_process_demand();
        return ControlFlow::Continue(());
      }
      #[cfg(test)]
      Event::Update(data, temperatures, memory_activity, thermal_state, disks, sampled) => {
        self.memory_activity = memory_activity;
        self.thermal_state = thermal_state;
        self.disks = disks;
        self.disk_sampled = Some(sampled);
        self.temperatures.push(temperatures, &data.temp);
        self.update_metrics(*data);
        return ControlFlow::Continue(());
      }
      #[cfg(test)]
      Event::Procs { showing, procs } => {
        self.update_procs(showing, procs);
        return ControlFlow::Continue(());
      }
      Event::Info(result) => {
        if let Some(info) = &mut self.info {
          info.complete(result);
        }
        return ControlFlow::Continue(());
      }
      // switching away is done typing: keys back as shortcuts, the filter stays
      Event::FocusLost => {
        self.unfocused = true;
        self.proc_view.end_typing();
        self.info.iter_mut().for_each(|info| info.typing = false);
        self.sync_process_demand();
        return ControlFlow::Continue(());
      }
      Event::FocusGained => {
        self.unfocused = false;
        self.sync_process_demand();
        return ControlFlow::Continue(());
      }
      Event::Capabilities(caps) => {
        self.set_capabilities(caps);
        return ControlFlow::Continue(());
      }
      Event::CellPixels(pixels) => {
        self.cell_pixels = measured_cell_pixels().or(Some(pixels));
        return ControlFlow::Continue(());
      }
      Event::Resize => {
        if !self.refresh_cell_pixels() {
          self.geometry_unknown = true;
          self.cell_pixels = None;
        }
        return ControlFlow::Continue(());
      }
      Event::Tick => return ControlFlow::Continue(()),
      Event::Failed(_) => return ControlFlow::Break(()),
    };

    *msec.write().unwrap() = self.cfg.interval();
    self.sync_info_worker();
    self.sync_process_demand();
    flow
  }

  /// Processes an event and tells the loop whether the screen can have changed.
  fn apply_event(&mut self, event: Event, msec: &RwLock<u32>) -> WithError<ControlFlow<(), bool>> {
    if let Event::Failed(err) = event {
      return Err(err.into());
    }
    if let Event::SourceState(state) = &event
      && self.source_state == Some(*state)
    {
      return Ok(ControlFlow::Continue(false));
    }
    if let Event::SourceCadence(cadence, false) = &event
      && self.cfg.interval() == cadence.effective_ms
    {
      return Ok(ControlFlow::Continue(false));
    }
    if matches!(event, Event::Tick) {
      if self.bluetooth_detail.is_some()
        && self.bluetooth_rendered_age
          != self.bluetooth_snapshot().and_then(|snapshot| snapshot.age_ms).map(|age| age / 1000)
      {
        return Ok(ControlFlow::Continue(true));
      }
      let fresh = self.source_live();
      if self.source_commands.is_some() && self.source_fresh != fresh {
        self.source_fresh = fresh;
        if !fresh {
          self.kill.close();
        }
        return Ok(ControlFlow::Continue(true));
      }
      if self.info.as_ref().is_some_and(Info::age_changed) {
        return Ok(ControlFlow::Continue(true));
      }
      if self.process_demand() != ProcessDemand::None
        && self.process_rendered_age
          != self.process_sampled.map(|sampled| sampled.elapsed().as_secs())
      {
        return Ok(ControlFlow::Continue(true));
      }
      if !fresh {
        return Ok(ControlFlow::Continue(false));
      }
      if self.fans_visible() {
        return Ok(ControlFlow::Continue(false));
      }
      if !self.cfg.animate_fans
        || self.unfocused
        || !self.fan_motion_visible
        || !self.fans.spinning()
      {
        return Ok(ControlFlow::Continue(false));
      }
      let before = self.fans.motion_glyph(self.fan_tick);
      self.fan_tick = self.fan_tick.wrapping_add(1);
      let changed = self.fans.motion_glyph(self.fan_tick) != before;
      self.fan_phase ^= changed;
      return Ok(ControlFlow::Continue(changed));
    }
    Ok(self.handle_event(event, msec).map_continue(|()| true))
  }

  /// Applies a key press to the app state. Returns `Break` when the app should quit. The help
  /// overlay takes every key while it is open, then the info overlay (`?` opens the help over it)
  /// and the kill popup; then keys of the process panel (only while it is on screen) take
  /// precedence, and while a filter is typed every key except Ctrl-C goes to it.
  fn handle_key(&mut self, key: KeyEvent) -> ControlFlow<()> {
    if !self.source_live() {
      self.kill.close();
    }
    if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
      return ControlFlow::Break(());
    }
    self.normalize_proc_selection();
    // `copied` shows until the next key
    self.proc_view.copied = false;

    if let Some(scroll) = self.help {
      self.help = match key.code {
        KeyCode::Esc | KeyCode::Char('?' | 'q') => None,
        KeyCode::Up => Some(scroll.saturating_sub(1)),
        KeyCode::Down => Some(scroll + 1),
        _ => Some(scroll),
      };
      return ControlFlow::Continue(());
    }

    if let Some(scroll) = self.bluetooth_detail {
      let page = usize::from(self.screen_area.height.saturating_sub(2)).max(1);
      self.bluetooth_detail = match key.code {
        KeyCode::Esc | KeyCode::Char('b' | 'q') => None,
        KeyCode::Up => Some(scroll.saturating_sub(1)),
        KeyCode::Down => Some(scroll.saturating_add(1)),
        KeyCode::PageUp => Some(scroll.saturating_sub(page)),
        KeyCode::PageDown => Some(scroll.saturating_add(page)),
        KeyCode::Home => Some(0),
        KeyCode::End => Some(usize::MAX),
        _ => Some(scroll),
      };
      return ControlFlow::Continue(());
    }

    if let Some(mut info) = self.info.take() {
      // the help opens over it, unless `?` is typed into its filter; the overlay sees the key
      // too (it clears `copied`)
      let help = key.code == KeyCode::Char('?') && !info.typing;
      self.help = help.then_some(0);
      if key.code == KeyCode::Char('r') && !info.typing {
        self.info_generation = self.info_generation.wrapping_add(1);
        info.request_refresh(self.info_generation);
      }
      self.info = info.handle_key(key, &*self.kill.sys).then_some(info);
      self.sync_info_worker();
      return ControlFlow::Continue(());
    }
    if self.kill.is_open() {
      self.kill.handle_key(key);
      return ControlFlow::Continue(());
    }

    // Filter text and existing overlays always get first refusal; panel digits remain text.
    if self.procs_visible()
      && self.proc_view.typing()
      && self.update_proc_view(|view| view.handle_key(key))
    {
      return ControlFlow::Continue(());
    }
    if self.handle_panel_key(key) {
      return ControlFlow::Continue(());
    }
    if self.procs_visible()
      && self.panels.focus == Panel::Processes
      && key.code == KeyCode::Right
      && (self.proc_view.summary_targets() || self.legacy_grouped_summary())
      && self.proc_view.selected_application()
    {
      self.panels.fullscreen = true;
    }
    if self.procs_visible()
      && self.panels.focus == Panel::Processes
      && self.update_proc_view(|view| view.handle_key(key))
    {
      return ControlFlow::Continue(());
    }

    match key.code {
      KeyCode::Char('q') => return ControlFlow::Break(()),
      KeyCode::Char('?') => self.help = Some(0),
      KeyCode::Char('b') => self.bluetooth_detail = Some(0),
      KeyCode::Char('r') => self.cfg.toggle_ratio_mode(),
      KeyCode::Char('A')
        if !key
          .modifiers
          .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
      {
        self.cfg.cycle_fan_fps()
      }
      KeyCode::Char('a') if key.modifiers == KeyModifiers::SHIFT => self.cfg.cycle_fan_fps(),
      KeyCode::Char('a') => self.cfg.toggle_animate_fans(),
      KeyCode::Char('+') => self.adjust_source_interval(true),
      KeyCode::Char('=') => self.adjust_source_interval(true), // fallback to press without shift
      KeyCode::Char('-') => self.adjust_source_interval(false),
      // a window too small for the list keeps it hidden whatever the setting says, so `p` would
      // change a setting without a change on screen
      KeyCode::Char('p') if self.procs_fit => self.cfg.toggle_procs(),
      KeyCode::Char('v') => self.cfg.toggle_view_type(),
      // the last `Char` arm: it takes every character left while the list is on screen
      KeyCode::Char(c)
        if self.procs_visible() && self.panels.focus == Panel::Processes && self.source_live() =>
      {
        match (c, self.proc_view.selected()) {
          ('i', Some(proc)) => {
            self.info_generation = self.info_generation.wrapping_add(1);
            self.info = Some(Info::new(proc, self.info_generation));
          }
          ('k', Some(proc)) => self.kill.open(proc),
          ('e', Some(proc)) if !proc.path.is_empty() => self.kill.sys.reveal(&proc.path),
          ('c', Some(proc)) if !proc.path.is_empty() => {
            self.kill.sys.copy(&proc.path);
            self.proc_view.copied = true;
          }
          _ => {}
        }
      }
      _ => {}
    }

    self.sync_info_worker();
    ControlFlow::Continue(())
  }

  /// Panel headers and lists capture clicks; help leaves links and text selection to the terminal.
  fn wants_mouse(&self) -> bool {
    self.help.is_none()
      && self.bluetooth_detail.is_none()
      && (self.procs_visible() || !self.panels.targets.is_empty())
  }

  /// Applies a mouse event at the cells of the last frame to the process list, only while the
  /// mouse is captured (events still on the way when capture turns off are dropped). While an
  /// overlay is open, they go to it; under the help to nothing.
  fn handle_mouse(&mut self, mouse: MouseEvent) {
    if !self.source_live() {
      self.kill.close();
    }
    if self.help.is_some() || self.bluetooth_detail.is_some() {
      return;
    }
    self.proc_view.copied = false;
    if let Some(info) = &mut self.info {
      info.handle_mouse(mouse);
    } else if self.kill.is_open() {
      self.kill.handle_mouse(mouse);
    } else if self.handle_panel_mouse(mouse) {
    } else if self.wants_mouse() && self.panels.focus == Panel::Processes {
      if self.proc_view.summary_targets()
        && matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
      {
        self.panels.fullscreen = true;
      }
      self.update_proc_view(|view| view.handle_mouse(mouse));
    }
  }

  /// Runs `f` on the process panel state and saves a changed sort order.
  fn update_proc_view<R>(&mut self, f: impl FnOnce(&mut ProcView) -> R) -> R {
    let sort = (self.proc_view.sort, self.proc_view.sort_desc);
    let grouped = self.proc_view.grouped;
    let result = f(&mut self.proc_view);
    if (self.proc_view.sort, self.proc_view.sort_desc) != sort {
      self.cfg.set_proc_sort(self.proc_view.sort, self.proc_view.sort_desc);
    }
    if self.proc_view.grouped != grouped {
      self.cfg.set_proc_grouped(self.proc_view.grouped);
    }
    self.normalize_proc_selection();
    result
  }

  /// Screen layout for the current settings and metrics.
  #[cfg(test)]
  fn layout(&self, area: Rect) -> LayoutPlan {
    self.legacy_layout(area).0
  }

  fn cooling_layout(&self, area: Rect, procs: bool) -> (LayoutPlan, Vec<Placement>) {
    cooling_layout::layout(
      area,
      procs,
      self.clusters.items.len(),
      !self.soc.vm,
      self.cooling.items().len(),
      self.cell_pixels(),
      self.native_enabled(),
    )
  }

  fn fans_visible(&self) -> bool {
    self.help.is_none()
      && self.bluetooth_detail.is_none()
      && self.info.is_none()
      && !self.kill.is_open()
      && self.cooling_detailed()
      && !self.placements.is_empty()
  }

  fn fan_frames_active(&self) -> bool {
    if !self.source_live() {
      return false;
    }
    self.fans_visible() && self.cfg.animate_fans && !self.unfocused && self.cooling.moving()
  }

  fn cell_pixels(&self) -> (u16, u16) {
    if self.geometry_unknown {
      return (8, 16);
    }
    self.cell_pixels.or(self.capabilities.map(|caps| caps.cell_pixels)).unwrap_or((8, 16))
  }

  fn native_enabled(&self) -> bool {
    self.capabilities.is_some() && !self.geometry_unknown
  }

  fn refresh_cell_pixels(&mut self) -> bool {
    if let Some(pixels) = measured_cell_pixels() {
      self.cell_pixels = Some(pixels);
      self.geometry_unknown = false;
      true
    } else {
      false
    }
  }

  fn set_capabilities(&mut self, caps: Capabilities) {
    self.capabilities = Some(caps);
    self.refresh_cell_pixels();
  }

  fn paint_text_fans(&self, buffer: &mut Buffer) {
    for (image, place) in self.cooling.items().iter().zip(&self.placements) {
      fan_text::render(
        buffer,
        place.image,
        &image.rgba,
        usize::from(place.side),
        self.cell_pixels(),
      );
    }
  }

  fn render_text_frame(&mut self, frame: &mut Frame) {
    // Terminal::draw may observe a resize before the input thread sends its resize event.
    if frame.area() != self.fan_base.area {
      self.render(frame);
    } else {
      frame.buffer_mut().clone_from(&self.fan_base);
      self.paint_text_fans(frame.buffer_mut());
    }
  }

  fn draw_fan_images(&mut self, images: &mut FanImages, moving_only: bool) -> io::Result<()> {
    // Keep complete image sequences atomic with the panic hook's terminal restoration.
    let mut out = stdout().lock();
    if !TERM_ACTIVE.load(Ordering::SeqCst) {
      return Ok(());
    }
    if !self.fans_visible() || !self.native_enabled() {
      return images.hide(&mut out);
    }
    let caps = self.capabilities.unwrap();
    let side = self.placements[0].side;
    if !self.cooling.rasterize(side, theme::fan_palette(caps), moving_only) {
      return Err(io::Error::other("fan image rasterization failed"));
    }
    for (slot, (image, place)) in self.cooling.items().iter().zip(&self.placements).enumerate() {
      if !moving_only || image.rotor.moving() {
        let r = place.image;
        images.render(&mut out, &image.rgba, side, slot, (r.x, r.y), (r.width, r.height))?;
      }
    }
    Ok(())
  }

  /// Layout of a frame for the window `area`, with the state that follows the window updated
  /// before anything is drawn: whether the process list fits, and whether it is on screen.
  fn layout_frame(&mut self, area: Rect) -> (LayoutPlan, Option<Rect>) {
    self.procs_fit = !area.is_empty();
    let (plan, placements, disk) = self.legacy_layout(area);
    self.placements = placements;
    // Layout pressure never discards the process selection or pauses a requested sample.
    // `f` can still show the complete list when the advanced grid has no table rectangle.
    self.set_procs_visible(self.cfg.show_procs);
    (plan, disk)
  }

  fn render(&mut self, f: &mut Frame) {
    self.process_rendered_age = self.process_sampled.map(|sampled| sampled.elapsed().as_secs());
    self.screen_area = f.area();
    if let Some(offset) = self.bluetooth_detail {
      self.render_bluetooth(f, offset);
      self.render_source_status(f);
      return;
    }
    self.normalize_proc_selection();
    #[cfg(test)]
    {
      self.widget_frames += 1;
    }
    if !self.panels_legacy() {
      self.render_panels(f);
      self.render_source_status(f);
      return;
    }
    let (plan, disk) = self.layout_frame(f.area());
    self.panels.targets = disk.map(|area| (Panel::Disk, area)).into_iter().collect();
    self.panels.targets.extend(plan.compute.map(|area| (Panel::Compute, area)));
    self.panels.targets.extend(plan.network.map(|area| (Panel::Network, area)));
    self.fan_motion_visible = self.help.is_none()
      && self.placements.is_empty()
      && self.fans.motion_glyph(0).is_some()
      && self.fan_area(&plan).is_some_and(|r| usize::from(r.width) >= self.fans.label().len() + 8);

    // the key hints go on the lowest box: the process box, or the metrics box without it
    self.render_metrics_box(f, &plan);
    self.cooling.render(f, &self.placements, self.cfg.fan_fps);
    if let Some(r) = plan.proc {
      if r.height < 6 {
        self.panels.targets.push((Panel::Processes, r));
        self.render_proc_summary(f, r);
      } else {
        self.render_proc_box(f, r);
      }
    } else {
      self.proc_view.clear_targets();
    }
    if let Some(area) = disk {
      self.render_disk_panel(f, area);
    }
    let overlay = plan.proc.filter(|area| area.height >= 6).unwrap_or(f.area());
    self.info.iter_mut().for_each(|info| info.render(f, overlay));
    self.kill.render(f, overlay);
    if let Some(scroll) = self.help {
      self.help = Some(help::render(f, f.area(), scroll));
    }
    if !self.native_enabled() && self.fans_visible() {
      self.cooling.rasterize(self.placements[0].side, theme::fan_mask_palette(), false);
      self.fan_base.clone_from(f.buffer_mut());
      self.paint_text_fans(f.buffer_mut());
    }
    self.render_source_status(f);
  }

  fn render_source_status(&self, frame: &mut Frame) {
    if self.source_commands.is_some() && !self.source_live() {
      let message = match self.source_state {
        Some(ConnectionState::Live) => "Sampling stale",
        Some(ConnectionState::Incompatible) => "Sampling incompatible · restart macmon",
        Some(ConnectionState::Connecting) => "Sampling connecting",
        _ => "Sampling disconnected · retrying",
      };
      frame.render_widget(Line::from(theme::dim(message)), Rect { height: 1, ..frame.area() });
    }
  }

  pub fn run_loop(&mut self, interval: Option<u32>) -> WithError<()> {
    // an interval from `-i` is used for this run only, the saved one stays
    if let Some(interval) = interval {
      self.cfg.set_run_interval(interval);
    }
    let msec = Arc::new(RwLock::new(self.cfg.interval()));

    let client = Client::connect_tui(
      self.cfg.interval(),
      interval.map(|interval| interval.clamp(crate::config::TUI_MIN_MS, crate::config::TUI_MAX_MS)),
      self.process_demand(),
    )?;
    let first = client
      .wait_after(None, Duration::from_secs(10))?
      .ok_or("sampling source did not become ready")?;
    self.apply_source(&first);
    let (tx, rx) = mpsc::channel::<Event>();
    let (commands, requested) = mpsc::channel();
    self.source_commands = Some(commands);
    let demand = Arc::new(Mutex::new(self.process_demand()));
    self.source_requested = Some(demand.clone());
    self.sync_process_demand();
    let slot = Arc::new(SourceSlot::default());
    self.source_frames = Some(Arc::clone(&slot));
    source_events(
      client,
      demand,
      tx.clone(),
      requested,
      slot,
      Some((first.session.clone(), first.revision)),
    );
    let info_tx = tx.clone();
    self.info_worker =
      Some(info_worker::Worker::new(move |result| info_tx.send(Event::Info(result)).is_ok()));
    self.sync_info_worker();

    drop(first);
    // the guard restores the terminal on every way out of here, `?` included
    let result = self.run_terminal(tx, rx, &msec);
    self.info_worker = None;
    self.source_commands = None;
    self.source_requested = None;
    self.source_frames = None;
    result
  }

  fn run_terminal(
    &mut self,
    tx: mpsc::Sender<Event>,
    rx: mpsc::Receiver<Event>,
    msec: &RwLock<u32>,
  ) -> WithError<()> {
    let (mut term, _guard) = enter_term()?;
    let mut images = FanImages::new().ok();
    self.refresh_cell_pixels();
    let detection = fan_protocol::detect(&mut stdout().lock(), images.as_mut())?;
    {
      if let Some(caps) = detection.capabilities {
        self.set_capabilities(caps);
      }
      self.cell_pixels = measured_cell_pixels().or(self.cell_pixels).or(detection.cell_pixels);
      for event in detection.early_events.into_iter().filter_map(input_event) {
        if self.apply_event(event, msec)?.is_break() {
          return Ok(());
        }
      }
    }
    run_inputs_thread(tx, 250, detection.pending);
    self.three_level_bars = theme::detect_three_level_bars();

    let mut mouse = false;
    let mut redraw = true;
    let mut clock = FrameClock::default();
    loop {
      if redraw {
        self.refresh_cell_pixels();
        let next = self.next_fan_placements(term.size()?.into());
        if (self.help.is_some()
          || self.bluetooth_detail.is_some()
          || self.info.is_some()
          || self.kill.is_open()
          || next != self.placements)
          && let Some(images) = &mut images
        {
          images.hide(&mut stdout().lock())?;
        }
        {
          let _output = stdout().lock();
          if !TERM_ACTIVE.load(Ordering::SeqCst) {
            return Ok(());
          }
          term.draw(|f| self.render(f))?;
          mouse = set_mouse_capture(&mut stdout(), mouse, self.wants_mouse())?;
        }
        if let Some(images) = &mut images {
          self.draw_fan_images(images, false)?;
        }
      }
      let active = self.fan_frames_active();
      clock.set_fps(self.cfg.fan_fps, Instant::now());
      clock.set_active(active, Instant::now());
      if let Some(delta) = clock.frame(Instant::now()) {
        self.cooling.frame(delta);
        if self.native_enabled()
          && let Some(images) = &mut images
        {
          self.draw_fan_images(images, true)?;
        } else {
          if !self.cooling.rasterize(self.placements[0].side, theme::fan_mask_palette(), true) {
            return Err("fan text rasterization failed".into());
          }
          let _output = stdout().lock();
          if !TERM_ACTIVE.load(Ordering::SeqCst) {
            return Ok(());
          }
          term.draw(|f| self.render_text_frame(f))?;
          #[cfg(test)]
          {
            self.text_animation_frames += 1;
            self.text_frame_times.push(Instant::now());
          }
        }
      }
      let event = if let Some(wait) = clock.wait(Instant::now()) {
        match rx.recv_timeout(wait) {
          Ok(event) => event,
          Err(mpsc::RecvTimeoutError::Timeout) => {
            redraw = false;
            continue;
          }
          Err(err) => return Err(err.into()),
        }
      } else {
        rx.recv()?
      };
      match self.apply_event(event, msec)? {
        ControlFlow::Continue(changed) => redraw = changed,
        ControlFlow::Break(()) => break,
      }
    }

    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use std::num::NonZeroU16;
  use std::ops::ControlFlow;
  use std::sync::atomic::AtomicBool;
  use std::sync::{Arc, Mutex, RwLock, mpsc};
  use std::time::{Duration, Instant};

  use macmon::{
    CpuTierInfo, CpuTierMetrics, DiskMetric, FanMetric, MemMetrics, MemoryActivity, Metrics,
    NetworkMetric, SocInfo, TempMetrics, ThermalState,
  };
  use ratatui::Terminal;
  use ratatui::backend::TestBackend;
  use ratatui::buffer::{Buffer, CellDiffOption};
  use ratatui::crossterm::ExecutableCommand;
  use ratatui::crossterm::event::{
    EnableMouseCapture, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
  };
  use ratatui::layout::{Margin, Rect};
  use ratatui::style::Modifier;

  use super::fan_protocol::Capabilities;
  use super::kill::tests::FakeSys;
  use super::layout::Metric;
  use super::theme::{self, gradient};
  use super::{App, Event, Panel, restore_term_once, run_procs_thread};
  use crate::config::{Config, ProcSort, RatioMode, TUI_MAX_MS, TUI_MIN_MS, TempConfig, ViewType};
  use crate::fds::{Kind, OpenFile};
  use crate::procs::ProcInfo;

  include!("ui_preview.rs");
  include!("fan_preview.rs");

  #[test]
  fn slow_terminal_retains_only_the_latest_frame_and_one_pending_notification() {
    let slot = super::SourceSlot::default();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut old = Vec::new();
    for revision in 1..=100 {
      let frame = std::sync::Arc::new(crate::source::Frame::fixture(revision, revision));
      old.push(std::sync::Arc::downgrade(&frame));
      assert!(slot.put(frame, &tx));
    }
    assert_eq!(rx.try_iter().count(), 1);
    assert!(old[..99].iter().all(|frame| frame.upgrade().is_none()));
    assert_eq!(slot.take().unwrap().revision, 100);
    assert!(slot.take().is_none());
    assert!(old[99].upgrade().is_none());
  }

  #[test]
  fn shared_process_revisions_do_not_add_system_history_and_heartbeats_do_not_draw() {
    let mut app = App::default();
    let (commands, _receiver) = std::sync::mpsc::channel();
    app.source_commands = Some(commands);
    let interval = RwLock::new(1000);
    let mut frame = crate::source::Frame::fixture(1, 1);
    app.apply_source(&frame);
    assert_eq!(app.mem.items.len(), 1);
    frame.revision = 2;
    app.apply_source(&frame);
    assert_eq!(app.mem.items.len(), 1, "process-only revision must not duplicate history");
    for _ in 0..5 {
      assert_eq!(
        app.apply_event(Event::SourceCadence(frame.cadence, false), &interval).unwrap(),
        ControlFlow::Continue(false)
      );
      assert_eq!(
        app
          .apply_event(Event::SourceState(crate::source::ConnectionState::Live), &interval)
          .unwrap(),
        ControlFlow::Continue(false)
      );
    }
    frame.sequence += 1;
    frame.revision += 1;
    app.apply_source(&frame);
    assert_eq!(app.mem.items.len(), 2);
    frame.session = "replacement".into();
    frame.sequence = 1;
    app.apply_source(&frame);
    assert_eq!(app.mem.items.len(), 1, "a new collector resets histories");
  }

  #[test]
  fn disconnected_or_stale_sources_pause_fans_and_keep_quit_available() {
    let mut app = network_app();
    let (commands, _receiver) = std::sync::mpsc::channel();
    app.source_commands = Some(commands);
    let interval = RwLock::new(1000);
    let mut frame = crate::source::Frame::fixture(1, 1);
    frame.sampled -= Duration::from_secs(4);
    app.apply_source(&frame);
    assert!(!app.source_live());
    assert!(!app.fan_frames_active());
    assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(false));
    app.source_state = Some(crate::source::ConnectionState::Disconnected);
    assert_eq!(app.apply_event(Event::Key(key('q')), &interval).unwrap(), ControlFlow::Break(()));
  }

  #[test]
  fn idle_heartbeats_do_not_draw_but_samples_and_resize_do() {
    let mut app = network_app();
    app.cfg.animate_fans = false;
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let interval = RwLock::new(1000);
    let mut frames = 1;
    terminal.draw(|frame| app.render(frame)).unwrap();
    for _ in 0..10 {
      let mut events = vec![Event::Tick, Event::Tick, Event::Tick, Event::Tick];
      events.push(Event::Update(
        Box::new(test_metrics()),
        Vec::new(),
        Default::default(),
        None,
        None,
        Instant::now(),
      ));
      let showing = app.procs_shown.showing().unwrap();
      events.push(Event::Procs { showing, procs: test_procs() });
      for event in events {
        if app.apply_event(event, &interval).unwrap() == ControlFlow::Continue(true) {
          terminal.draw(|frame| app.render(frame)).unwrap();
          frames += 1;
        }
      }
    }
    assert_eq!(frames, 21); // old loop: initial frame plus all 60 events
    assert_eq!(app.cfg.interval(), 1000);
    assert_eq!(app.proc_view.procs().unwrap().len(), 3);
    let resized = super::input_event(ratatui::crossterm::event::Event::Resize(60, 18)).unwrap();
    assert!(matches!(resized, Event::Resize));
    assert_eq!(app.apply_event(resized, &interval).unwrap(), ControlFlow::Continue(true));
  }

  #[test]
  fn fan_heartbeats_redraw_only_changed_frames_and_wrap_at_every_speed() {
    let interval = RwLock::new(10_000);
    for (rpms, changes) in [
      (vec![1, 1499], [false, false, false, true]),
      (vec![1200, 1500], [false, true, false, true]),
      (vec![2999], [false, true, false, true]),
      (vec![1200, 3000], [true; 4]),
      (vec![u32::MAX], [true; 4]),
    ] {
      let mut app = test_app();
      app.fan_motion_visible = true;
      app.fans.push(
        rpms.iter().map(|&rpm| FanMetric { name: "fan".into(), rpm, max_rpm: None }).collect(),
      );
      for changed in changes.into_iter().cycle().take(8) {
        assert_eq!(
          app.apply_event(Event::Tick, &interval).unwrap(),
          ControlFlow::Continue(changed)
        );
      }
      assert_eq!(app.fan_tick, 8);
      app.fan_tick = 255;
      assert_eq!(app.fans.motion_glyph(app.fan_tick), Some('╳'));
      assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(true));
      assert_eq!(app.fan_tick, 0);
      assert_eq!(app.fans.motion_glyph(app.fan_tick), Some('╋'));
      assert_eq!(*interval.read().unwrap(), 10_000);
    }
  }

  #[test]
  fn fan_motion_pauses_without_advancing_and_resumes_on_focus_gain() {
    let interval = RwLock::new(1000);
    let mut app = test_app();
    assert!(!app.fan_motion_visible);
    assert!(!app.unfocused);
    assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(false));
    assert_eq!(app.fan_tick, 0);
    let fan = |rpm| FanMetric { name: "fan".into(), rpm, max_rpm: Some(6000) };
    for (enabled, visible, unfocused, fans) in [
      (false, true, false, vec![fan(3000)]),
      (true, false, false, vec![fan(3000)]),
      (true, true, true, vec![fan(3000)]),
      (true, true, false, vec![fan(0)]),
      (true, true, false, vec![]),
    ] {
      app.cfg.animate_fans = enabled;
      app.fan_motion_visible = visible;
      app.unfocused = unfocused;
      app.fans.push(fans);
      app.fan_tick = 7;
      for _ in 0..8 {
        assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(false));
      }
      assert_eq!(app.fan_tick, 7);
      app.cfg.animate_fans = true;
      app.fan_motion_visible = true;
      app.unfocused = false;
      app.fans.push(vec![fan(3000)]);
      assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(true));
      assert_eq!(app.fan_tick, 8);
    }
    let lost = super::input_event(ratatui::crossterm::event::Event::FocusLost).unwrap();
    assert!(matches!(lost, Event::FocusLost));
    assert_eq!(app.apply_event(lost, &interval).unwrap(), ControlFlow::Continue(true));
    assert!(app.unfocused);
    assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(false));
    assert_eq!(app.fan_tick, 8);
    let gained = super::input_event(ratatui::crossterm::event::Event::FocusGained).unwrap();
    assert!(matches!(gained, Event::FocusGained));
    assert_eq!(app.apply_event(gained, &interval).unwrap(), ControlFlow::Continue(true));
    assert!(!app.unfocused);
    assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(true));
    assert_eq!(app.fan_tick, 9);
    assert_eq!(*interval.read().unwrap(), 1000);
  }

  #[test]
  fn drawn_fan_indicator_gates_motion_on_resize_help_and_missing_data() {
    let interval = RwLock::new(1000);
    let mut app = test_app_with(|m| m.fans[0].rpm = 3000);
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    for (width, height, help, visible) in [
      (120, 40, false, true),
      (60, 18, false, false),
      (120, 40, false, true),
      (120, 40, true, false),
      (120, 40, false, true),
    ] {
      terminal.backend_mut().resize(width, height);
      app.help = help.then_some(0);
      let before = app.fan_tick;
      terminal.draw(|f| app.render(f)).unwrap();
      assert_eq!(app.fan_motion_visible, visible, "{width}x{height}, help {help}");
      assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(visible));
      assert_eq!(app.fan_tick, before + u8::from(visible));
    }
    app.help = None;
    let before = terminal.draw(|f| app.render(f)).unwrap().buffer.clone();
    app.cfg.animate_fans = false;
    let buf = terminal.draw(|f| app.render(f)).unwrap().buffer.clone();
    let area = app.fan_area(&app.layout(buf.area)).unwrap();
    assert_eq!(row(&before, area.bottom() - 1), row(&buf, area.bottom() - 1));
    assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(false));

    app.cfg.animate_fans = true;
    for rpm in [Some(0), None] {
      app.fans.push(
        rpm.into_iter().map(|rpm| FanMetric { name: "fan".into(), rpm, max_rpm: None }).collect(),
      );
      let buf = terminal.draw(|f| app.render(f)).unwrap().buffer.clone();
      let screen = screen_text(&buf);
      assert_eq!(screen.contains("0 rpm"), rpm.is_some());
      assert_eq!(app.fan_motion_visible, rpm.is_some());
      assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(false));
    }
  }

  #[test]
  fn changing_rpm_bands_never_change_orientation_without_an_allowed_heartbeat() {
    let interval = RwLock::new(250);
    let mut app = test_app_with(|m| m.fans[0].rpm = 1499);
    let displayed = |app: &mut App| {
      let buf = render_buffer(app, 120, 40);
      buf
        .content
        .iter()
        .filter_map(|c| match c.symbol() {
          "╋" => Some('╋'),
          "╳" => Some('╳'),
          _ => None,
        })
        .collect::<String>()
    };
    assert_eq!(displayed(&mut app), "╋");
    for _ in 0..2 {
      assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(false));
    }
    assert_eq!(app.fan_tick, 2);
    let mut last = displayed(&mut app);
    for focused in [false, true] {
      assert_eq!(
        app
          .apply_event(if focused { Event::FocusGained } else { Event::FocusLost }, &interval)
          .unwrap(),
        ControlFlow::Continue(true)
      );
      for rpm in [1500, 1499, 3000, 2999, 1500, 3000] {
        let mut metrics = test_metrics();
        metrics.fans[0].rpm = rpm;
        assert_eq!(
          app
            .apply_event(
              Event::Update(
                Box::new(metrics),
                Vec::new(),
                Default::default(),
                None,
                None,
                Instant::now()
              ),
              &interval
            )
            .unwrap(),
          ControlFlow::Continue(true)
        );
        assert_eq!(displayed(&mut app), last, "sampling {rpm} must not turn the fan");
        if !focused {
          assert_eq!(
            app.apply_event(Event::Tick, &interval).unwrap(),
            ControlFlow::Continue(false)
          );
          assert_eq!(displayed(&mut app), last);
        }
      }
    }
    // With the window focused, only the next eligible Tick advances the saved orientation.
    for _ in 0..4 {
      assert_eq!(app.apply_event(Event::Tick, &interval).unwrap(), ControlFlow::Continue(true));
      let current = displayed(&mut app);
      assert_ne!(current, last);
      last = current;
    }
    assert_eq!(*interval.read().unwrap(), 250);
  }

  #[test]
  fn resizing_retains_process_samples_and_selection_with_full_view_available() {
    for vm in [false, true] {
      let mut app = network_app();
      app.soc.vm = vm;
      let mut app = with_procs(app, test_procs());
      let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
      let interval = RwLock::new(10_000);
      terminal.draw(|frame| app.render(frame)).unwrap();
      let previous = app.procs_shown.showing().unwrap();
      for (width, height) in [(60, 18), (80, 24)] {
        terminal.backend_mut().resize(width, height);
        assert_eq!(app.apply_event(Event::Resize, &interval).unwrap(), ControlFlow::Continue(true));
        let buf = terminal.draw(|frame| app.render(frame)).unwrap().buffer.clone();
        assert_eq!(buf.area, Rect::new(0, 0, width, height));
        assert!(app.procs_visible());
        assert_eq!(app.proc_view.procs().unwrap().len(), 3);
        let network = app.layout(buf.area).network.unwrap();
        assert!(network.right() <= width && network.bottom() <= height);
        assert!(row(&buf, network.y + 1).contains("↓ RX/s"));
      }
      let current = app.procs_shown.showing().unwrap();
      assert_eq!(current, previous);
      assert!(
        app
          .apply_event(Event::Procs { showing: previous, procs: test_procs() }, &interval)
          .unwrap()
          .is_continue()
      );
      assert_eq!(app.proc_view.procs().unwrap().len(), 3);
      assert!(
        app
          .apply_event(Event::Procs { showing: current, procs: test_procs() }, &interval)
          .unwrap()
          .is_continue()
      );
      assert_eq!(app.proc_view.procs().unwrap().len(), 3);
    }
  }

  #[test]
  fn redraw_gate_preserves_focus_quit_and_sampler_errors() {
    let mut app = with_procs(network_app(), test_procs());
    let interval = RwLock::new(1000);
    assert_eq!(
      app.apply_event(Event::Key(key('/')), &interval).unwrap(),
      ControlFlow::Continue(true)
    );
    assert!(app.proc_view.typing());
    assert_eq!(app.apply_event(Event::FocusLost, &interval).unwrap(), ControlFlow::Continue(true));
    assert!(!app.proc_view.typing());
    assert_eq!(app.apply_event(Event::Key(key('q')), &interval).unwrap(), ControlFlow::Break(()));
    assert_eq!(
      app.apply_event(Event::Failed("sampling failed".into()), &interval).unwrap_err().to_string(),
      "sampling failed"
    );
  }

  #[test]
  fn incoming_samples_reorder_network_without_mutating_it_during_render() {
    let mut app = network_app();
    assert_eq!(app.network.as_ref().unwrap()[0].name, "en0");
    let mut metrics = test_metrics();
    let mut network = app.network.clone().unwrap();
    network.iter_mut().find(|m| m.name == "utun0").unwrap().rx_bytes_per_sec = Some(10_000_000.0);
    metrics.network = Some(network);
    app.update_metrics(metrics);
    assert_eq!(app.network.as_ref().unwrap()[0].name, "utun0");
    let order: Vec<_> = app.network.as_ref().unwrap().iter().map(|m| m.name.clone()).collect();
    for (width, height) in [(80, 24), (60, 18), (200, 50)] {
      let buf = render_buffer(&mut app, width, height);
      let rect = app.layout(buf.area).network.unwrap();
      assert!(row(&buf, rect.y + 2).contains("utun0"));
    }
    assert_eq!(
      app.network.as_ref().unwrap().iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
      order
    );
  }

  #[test]
  fn network_rates_have_direction_colors_alignment_and_unknown_values() {
    let mut app = network_app();
    let buf = render_buffer(&mut app, 80, 24);
    let rect = app.layout(buf.area).network.unwrap();
    let first = row(&buf, rect.y + 2);
    let x = x_of(&first, "1.0 MiB/s");
    assert_eq!(buf[(x, rect.y + 2)].fg, theme::DOWNLOAD);
    assert!(buf[(x, rect.y + 2)].modifier.contains(Modifier::BOLD));
    let second = row(&buf, rect.y + 3);
    let y = rect.y + 3;
    assert_eq!(buf[(x_of(&second, "—"), y)].fg, theme::DIM);
    assert!(row(&buf, rect.y + 1).contains("↓ RX/s"));
    assert!(row(&buf, rect.y + 1).contains("↑ TX/s"));
    // Both receive values end at the same column despite having different widths.
    assert_eq!(
      x + "1.0 MiB/s".chars().count() as u16,
      x_of(&second, "512.0 B/s") + "512.0 B/s".chars().count() as u16
    );
  }

  #[test]
  fn metric_accents_keep_small_window_corners_and_units() {
    let mut app = network_app();
    for (width, height) in [(80, 24), (60, 18), (120, 40), (5, 3), (1, 1)] {
      let buf = render_buffer(&mut app, width, height);
      let plan = app.layout(buf.area);
      for (_, rect) in plan.boxes {
        if rect.width >= 2 && rect.height >= 2 {
          assert_eq!(buf[(rect.x, rect.y)].symbol(), "╭");
          assert_eq!(buf[(rect.right() - 1, rect.bottom() - 1)].symbol(), "╯");
        }
      }
      if width == 80 {
        let screen = screen_text(&buf);
        assert!(screen.contains("1.0 TiB") && screen.contains("1.0 MiB/s"));
      }
    }
  }

  fn key(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
  }

  fn press(app: &mut App, code: KeyCode) -> ControlFlow<()> {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
  }

  fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
    MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE }
  }

  fn click(app: &mut App, x: u16, y: u16) {
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y))
  }

  /// Screen column where `text` starts in the rendered `line`.
  fn x_of(line: &str, text: &str) -> u16 {
    let i = line.find(text).unwrap_or_else(|| panic!("no {text:?} in {line}"));
    line[..i].chars().count() as u16
  }

  fn test_soc() -> SocInfo {
    let tier =
      |label: &str| CpuTierInfo { label: label.to_string(), cores: 6, freqs: vec![800, 3200] };
    SocInfo {
      chip_name: "Apple M3 Pro".to_string(),
      memory_gb: 36,
      cpu_tiers: vec![tier("E"), tier("P")],
      gpu_cores: 18,
      gpu_freqs: vec![0, 400, 1400],
      ..Default::default()
    }
  }

  /// Sampled CPU tier with real core rows matching the fixture's installed count.
  fn cpu_tier(
    label: &str,
    count: usize,
    freq_mhz: u32,
    scaled_ratio: f32,
    active_ratio: f32,
  ) -> CpuTierMetrics {
    let label = label.to_string();
    let cores = (0..count)
      .map(|core_id| macmon::CpuCoreMetrics {
        die_id: 0,
        core_id,
        freq_mhz,
        scaled_ratio,
        active_ratio,
      })
      .collect();
    CpuTierMetrics { label, freq_mhz, scaled_ratio, active_ratio, cores }
  }

  fn test_metrics() -> Metrics {
    Metrics {
      temp: TempMetrics { cpu_temp_avg: Some(45.0), gpu_temp_avg: Some(40.0) },
      memory: MemMetrics {
        ram_total: 36 << 30,
        ram_usage: 20 << 30,
        swap_total: 2 << 30,
        swap_usage: 1 << 30,
      },
      fans: vec![FanMetric { name: "fan0".to_string(), rpm: 1200, max_rpm: Some(6000) }],
      cpu_scaled_ratio: 0.595,
      cpu_active_ratio: 0.65,
      cpu_tiers: vec![cpu_tier("E", 6, 1800, 0.42, 0.5), cpu_tier("P", 6, 3200, 0.77, 0.8)],
      gpu_freq_mhz: 1400,
      gpu_scaled_ratio: 0.23,
      gpu_active_ratio: 0.3,
      cpu_power: 4.5,
      gpu_power: 2.0,
      ane_power: 0.1,
      all_power: 6.6,
      sys_power: 12.0,
      ..Default::default()
    }
  }

  /// App for `test_soc` with a few samples of `test_metrics` changed by `edit`.
  fn test_app_with(edit: impl Fn(&mut Metrics)) -> App {
    // Existing metric/table regressions exercise the all-expanded advanced layout.
    let mut cfg = Config::default();
    cfg.panel_details = [true; 6];
    cfg.proc_grouped = false;
    let mut app = App::from_parts(test_soc(), cfg);
    // Legacy metric/process tests exercise the compact RPM path. Complete native/text fans
    // and their adaptive placement are covered with valid cell geometry in fan_preview.
    app.cell_pixels = Some((0, 0));
    for _ in 0..3 {
      let mut metrics = test_metrics();
      edit(&mut metrics);
      app.update_metrics(metrics);
    }
    app
  }

  fn test_app() -> App {
    test_app_with(|_| {})
  }

  fn network_app() -> App {
    test_app_with(|m| {
      m.network = Some(vec![
        NetworkMetric { name: "anpi0".into(), ..Default::default() },
        NetworkMetric {
          name: "en0".into(),
          rx_bytes: 1u64 << 40,
          tx_bytes: 1u64 << 30,
          rx_bytes_per_sec: Some(1048576.0),
          tx_bytes_per_sec: Some(0.0),
        },
        NetworkMetric {
          name: "utun0".into(),
          rx_bytes: 10000,
          tx_bytes: 20000,
          rx_bytes_per_sec: Some(512.0),
          tx_bytes_per_sec: None,
        },
        NetworkMetric { name: "awdl0".into(), rx_bytes: 1024, ..Default::default() },
      ]);
    })
  }

  #[test]
  fn network_table_fits_totals_at_80_columns_and_orders_busiest_interfaces_first() {
    for height in [24, 50] {
      let mut app = network_app();
      let buf = render_buffer(&mut app, 80, height);
      let area = app.layout(buf.area).network.unwrap();
      assert_eq!(area.width, 78);
      assert!(row(&buf, area.y).contains("Network 3/4"));
      let header = row(&buf, area.y + 1);
      for label in ["Interface", "RX/s", "TX/s", "RX total", "TX total"] {
        assert!(header.contains(label), "{header}");
      }
      let first = row(&buf, area.y + 2);
      for text in ["en0", "1.0 MiB/s", "0.0 B/s", "1.0 TiB", "1.0 GiB"] {
        assert!(first.contains(text), "{first}");
      }
      assert!(row(&buf, area.y + 3).contains("utun0"));
      assert!(row(&buf, area.y + 3).contains('—'));
      assert!(row(&buf, area.y + 4).contains("anpi0"));
      // Identical pending traffic is tied by name, independently of cumulative counters.
      assert!(!screen_text(&buf).contains("awdl0"));
    }
  }

  #[test]
  fn virtual_machine_keeps_three_network_rows_at_80_by_24() {
    let mut app = network_app();
    app.soc.vm = true;
    let buf = render_buffer(&mut app, 80, 24);
    let plan = app.layout(buf.area);
    let area = plan.network.unwrap();
    assert!(row(&buf, area.y).contains("Network 3/4"));
    for (offset, name) in [(2, "en0"), (3, "utun0"), (4, "anpi0")] {
      assert!(row(&buf, area.y + offset).contains(name));
    }
    assert_eq!(plan.boxes.len(), 4);
    assert!(
      plan.boxes.iter().all(|(m, _)| matches!(m, Metric::Cluster(_) | Metric::Gpu | Metric::Ram))
    );
    assert!(!screen_text(&buf).contains("ANE"));
  }

  #[test]
  fn network_table_drops_whole_columns_and_shows_how_many_interfaces_fit() {
    for (width, columns) in [(80, 5), (60, 4), (45, 3), (33, 2), (20, 1)] {
      let mut app = network_app();
      let buf = render_buffer(&mut app, width, 50);
      let area = app.layout(buf.area).network.unwrap();
      let header = row(&buf, area.y + 1);
      for (i, label) in
        ["Interface", "RX/s", "TX/s", "RX total", "TX total"].into_iter().enumerate()
      {
        assert_eq!(header.contains(label), i < columns, "{width}: {header}");
      }
    }
    let mut app = network_app();
    let buf = render_buffer(&mut app, 80, 12);
    let area = app.layout(buf.area).network.unwrap();
    assert!(row(&buf, area.y).contains("Network 1/4"));
    assert!(row(&buf, area.y + 2).contains("en0"));
    assert!(app.layout(Rect::new(0, 0, 80, 8)).network.is_none());
  }

  #[test]
  fn network_table_distinguishes_unavailable_from_no_active_interfaces() {
    for (network, status) in [(None, "unavailable"), (Some(vec![]), "No reported interfaces")] {
      let mut app = test_app();
      app.network = network;
      assert!(render_to_string(&mut app, 80, 24).contains(status));
    }
  }

  /// `test_app` saving its settings to `file`.
  fn saving_app(file: &TempConfig) -> App {
    let mut cfg = Config::load_from(Some(file.path()));
    cfg.panel_details = [true; 6];
    App { cfg, ..test_app() }
  }

  fn render_buffer(app: &mut App, width: u16, height: u16) -> Buffer {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|f| app.render(f)).unwrap();
    term.backend().buffer().clone()
  }

  /// Text of the whole frame, row after row.
  fn screen_text(buf: &Buffer) -> String {
    buf.content.iter().map(|cell| cell.symbol()).collect()
  }

  fn render_to_string(app: &mut App, width: u16, height: u16) -> String {
    screen_text(&render_buffer(app, width, height))
  }

  fn row(buf: &Buffer, y: u16) -> String {
    (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
  }

  /// Screen row where processes start in a 200×50 advanced window: 40% metrics plus Disk's strip.
  const PROC_Y: u16 = 23;

  /// Text of row `y` of the process box in a 200x50 window: 0 is the title, 1 the header.
  fn proc_row(buf: &Buffer, y: u16) -> String {
    row(buf, PROC_Y + y)
  }

  /// Processes that all have a power reading, without readable paths.
  fn test_procs() -> Vec<ProcInfo> {
    let proc = |pid: i32, name: &str| ProcInfo {
      meta: Default::default(),
      pid,
      name: name.to_string(),
      path: String::new(),
      user: "root".to_string(),
      cpu_pct: 12.5,
      cpu_time_ns: 0,
      mem_bytes: 64 << 20,
      power_w: Some(0.5),
      gpu_pct: 3.0,
      started: None,
    };
    vec![proc(1, "launchd"), proc(631, "WindowServer"), proc(2301, "Safari")]
  }

  /// Path of the varied processes.
  const WINDOW_SERVER: &str =
    "/System/Library/PrivateFrameworks/SkyLight.framework/Versions/A/Resources/WindowServer";

  /// Processes with different values, one of them (root's launchd) without a power reading and a
  /// start time; the others started at the second of their pid, as in `FakeSys`.
  fn varied_procs() -> Vec<ProcInfo> {
    let path = |name: &str| match name {
      "launchd" => "/sbin/launchd".to_string(),
      "WindowServer" => WINDOW_SERVER.to_string(),
      _ => format!("/Applications/{name}.app/Contents/MacOS/{name}"),
    };
    let proc = |pid: i32, name: &str, cpu, secs: u64, mem_mb: u64, power_w, gpu_pct| ProcInfo {
      meta: Default::default(),
      pid,
      name: name.to_string(),
      path: path(name),
      user: if pid < 100 { "root" } else { "vlad" }.to_string(),
      cpu_pct: cpu,
      cpu_time_ns: secs * 1_000_000_000,
      mem_bytes: mem_mb << 20,
      power_w,
      gpu_pct,
      started: (pid >= 100).then_some((pid as u64, 0)),
    };
    vec![
      proc(1, "launchd", 0.0, 3 * 3600 + 25 * 60 + 7, 20, None, 0.0),
      proc(631, "WindowServer", 25.0, 2 * 86_400 + 5 * 3600, 300, Some(1.5), 40.0),
      proc(2301, "Safari", 12.0, 754, 1536, Some(0.8), 5.0),
    ]
  }

  /// Hands `procs` to `app` as a sample of the panel's latest showing.
  fn put_procs(app: &mut App, procs: Vec<ProcInfo>) {
    let showing = app.procs_shown.state.lock().unwrap().count;
    app.update_procs(showing, procs);
  }

  /// `app` with the process panel on screen at 200x50 and `procs` in it.
  fn with_procs(mut app: App, procs: Vec<ProcInfo>) -> App {
    render_buffer(&mut app, 200, 50);
    put_procs(&mut app, procs);
    app
  }

  /// `test_app` with the process panel on screen at 200x50 and `procs` in it.
  fn app_with_procs(procs: Vec<ProcInfo>) -> App {
    with_procs(test_app(), procs)
  }

  /// App with 100 processes `proc0`… (pids 1000…) in the same order by CPU and pid; 24 of them
  /// fit in a 200x50 window.
  fn hundred_procs_app() -> App {
    let procs = (0..100).map(|i| ProcInfo {
      meta: Default::default(),
      pid: 1000 + i,
      name: format!("proc{i}"),
      ..test_procs()[0].clone()
    });
    let mut app = app_with_procs(procs.collect());
    render_buffer(&mut app, 200, 50);
    app
  }

  fn shown_pids(app: &App) -> Vec<i32> {
    app.proc_view.rows().map(|p| p.pid).collect()
  }

  #[test]
  fn restoring_the_terminal_turns_mouse_capture_off_once() {
    let _session = super::fan_images::TEST_SESSION.lock().unwrap();
    let active = AtomicBool::new(true);
    let mut out = vec![];
    let mut raw_off = 0;
    assert!(restore_term_once(&active, &mut out, || {
      raw_off += 1;
      Ok(())
    }));

    // every mouse mode that mouse capture turns on goes off, then back to the main screen
    let text = String::from_utf8(out).unwrap();
    let mut on = vec![];
    on.execute(EnableMouseCapture).unwrap();
    let on = String::from_utf8(on).unwrap();
    let modes: Vec<&str> = on.split("\x1b[?").filter_map(|mode| mode.strip_suffix('h')).collect();
    assert_eq!(modes.len(), 5, "{on:?}");
    for mode in modes {
      assert!(text.contains(&format!("\x1b[?{mode}l")), "{mode} stays on: {text:?}");
    }
    assert!(text.contains("\x1b[?1004l"), "focus reports stay on: {text:?}");
    // the main screen, with the cursor that drawing hid (a panic never drops the terminal)
    assert!(text.ends_with("\x1b[?1049l\x1b[?25h"), "{text:?}");
    assert_eq!(raw_off, 1);

    // the normal exit, the guard of an error return and the panic hook can all get here: only
    // the first one writes anything
    let mut out = vec![];
    assert!(!restore_term_once(&active, &mut out, || {
      raw_off += 1;
      Ok(())
    }));
    assert!(out.is_empty());
    assert_eq!(raw_off, 1);
  }

  #[test]
  fn quit_keys_break() {
    let mut app = App::default();
    assert_eq!(app.handle_key(key('q')), ControlFlow::Break(()));

    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(app.handle_key(ctrl_c), ControlFlow::Break(()));
  }

  #[test]
  fn setting_keys_change_and_save_the_config() {
    let file = TempConfig::new("setting_keys_change_and_save_the_config");
    let mut app = saving_app(&file);

    // a: saves only the motion choice, preserving the saved and active sample intervals
    assert!(app.cfg.animate_fans);
    for enabled in [false, true] {
      assert!(app.handle_key(key('a')).is_continue());
      assert_eq!(app.cfg.animate_fans, enabled);
      assert_eq!(file.saved()["animate_fans"], enabled);
      assert_eq!(app.cfg.interval(), 1000);
      assert_eq!(file.saved()["interval"], 1000);
      assert_eq!(file.saved()["view_type"], "Sparkline");
    }

    // r: active ratios, E-CPU 50 % instead of 42 %
    assert!(app.handle_key(key('r')).is_continue());
    assert_eq!(file.saved()["ratio_mode"], "Active");
    assert!(render_to_string(&mut app, 200, 50).contains("╭─ E-CPU 50% @ 1800 MHz ─"));

    // -/+ step the interval by 250 ms; `=` is `+` without shift
    for (c, interval) in [('+', 1250), ('=', 1500), ('-', 1250)] {
      assert!(app.handle_key(key(c)).is_continue());
      let saved = (app.cfg.interval(), file.saved()["interval"].clone());
      assert_eq!(saved, (interval, interval.into()), "{c}");
    }

    // v: the load boxes become gauges filled to the load, saved under the released name
    assert!(app.handle_key(key('v')).is_continue());
    assert_eq!(file.saved()["view_type"], "Gauge");
    let buf = render_buffer(&mut app, 200, 50);
    let gauge = app.layout(buf.area).boxes[0].1.inner(Margin::new(1, 1));
    let filled = (f64::from(gauge.width) * 0.5).round() as usize;
    let line = format!("{}{}", "█".repeat(filled), " ".repeat(usize::from(gauge.width) - filled));
    for y in gauge.top()..gauge.bottom() {
      let cells: String = (gauge.left()..gauge.right()).map(|x| buf[(x, y)].symbol()).collect();
      assert_eq!(cells, line, "row {y}");
    }
    // the key hints show the settings
    let hints = " view | raw  | animate | -/+  1250ms ─╯";
    assert!(row(&buf, 49).ends_with(hints), "{}", row(&buf, 49));

    assert!(app.handle_key(key('v')).is_continue());
    assert_eq!(app.cfg.view_type, ViewType::Graph);
    assert_eq!(file.saved()["view_type"], "Sparkline");
  }

  #[test]
  fn the_footer_keeps_its_width_through_the_modes_and_intervals() {
    let mut app = test_app();
    let width = |app: &App| {
      app.footer_hints().iter().flatten().map(ratatui::text::Span::width).sum::<usize>()
    };
    let start = width(&app);
    app.cfg.ratio_mode = RatioMode::Active;
    assert_eq!(width(&app), start);
    app.cfg.animate_fans = false;
    assert_eq!(width(&app), start);
    for interval in [TUI_MIN_MS, TUI_MAX_MS] {
      app.cfg.set_run_interval(interval);
      assert_eq!(width(&app), start, "{interval}");
    }
  }

  #[test]
  fn p_toggles_sampling_even_when_the_advanced_table_does_not_fit() {
    let file = TempConfig::new("p_toggles_the_list_unless_the_window_is_too_small");
    let mut app = with_procs(saving_app(&file), varied_procs());
    assert!(app.procs_visible());

    // Hidden: metrics fill the space above Disk, and no process is sampled.
    assert!(app.handle_key(key('p')).is_continue());
    assert_eq!(file.saved()["show_procs"], false);
    let buf = render_buffer(&mut app, 200, 50);
    assert_eq!(app.layout(buf.area).top, Some(Rect { height: 47, ..buf.area }));
    assert_eq!(app.legacy_layout(buf.area).2, Some(Rect::new(0, 47, 200, 3)));
    assert!(screen_text(&buf).contains("7 Disk"));
    assert!(!screen_text(&buf).contains("WindowServer") && !app.procs_visible());

    // shown again: collecting until the next sample
    assert!(app.handle_key(key('p')).is_continue());
    assert_eq!(file.saved()["show_procs"], true);
    assert!(render_to_string(&mut app, 200, 50).contains("collecting…"));
    assert!(app.procs_visible());

    // A short window keeps sampling; p can still stop it, while f can show the full table.
    let buf = render_buffer(&mut app, 100, 12);
    assert!(app.procs_visible());
    assert!(app.handle_key(key('p')).is_continue());
    assert!(!app.cfg.show_procs);
    assert!(row(&buf, 11).contains("procs"), "{}", row(&buf, 11));
  }

  #[test]
  fn help_opens_over_the_screen_and_closes() {
    let file = TempConfig::new("help_opens_over_the_screen_and_closes");
    let mut app = with_procs(saving_app(&file), varied_procs());
    assert!(press(&mut app, KeyCode::Down).is_continue());
    let screen = render_to_string(&mut app, 200, 50);

    assert!(app.handle_key(key('?')).is_continue());
    let help = render_to_string(&mut app, 200, 50);
    assert!(help.contains("╭─ help ─") && help.contains("show / hide the processes"));

    // other keys do nothing while it is open; `q`, Esc and `?` close it, and only it
    for c in ['p', 'v', 'r', '+', 's', '/'] {
      assert!(app.handle_key(key(c)).is_continue());
    }
    assert!(!file.path().exists(), "nothing saved");
    assert!(app.handle_key(key('q')).is_continue(), "q closes the help");
    assert_eq!(render_to_string(&mut app, 200, 50), screen);
    for close in [KeyCode::Esc, KeyCode::Char('?')] {
      assert!(app.handle_key(key('?')).is_continue());
      assert!(press(&mut app, close).is_continue());
      assert!(app.help.is_none(), "{close:?}");
    }
    assert_eq!(app.proc_view.selected_pid(), Some(631));
  }

  #[test]
  fn help_draws_in_any_window_even_without_rows_or_columns() {
    for (width, height) in [(5, 0), (0, 5), (0, 0), (1, 1), (3, 2), (80, 1), (1, 24)] {
      let mut app = with_procs(test_app(), varied_procs());
      assert!(app.handle_key(key('?')).is_continue());
      render_buffer(&mut app, width, height); // must not panic
      assert!(app.help.is_some(), "{width}x{height}");
    }
  }

  #[test]
  fn help_links_the_support_page_centered_and_only_when_the_line_fits() {
    let text = "buymeacoffee.com/vladkens";
    let link = format!("\x1b]8;;https://{text}\x1b\\{text}\x1b]8;;\x1b\\");
    let mut app = with_procs(test_app(), varied_procs());
    assert!(app.handle_key(key('?')).is_continue());

    let buf = render_buffer(&mut app, 200, 60);
    let at = buf.content.iter().position(|cell| cell.symbol() == link).expect("no link");
    assert_eq!(
      buf.content[at].diff_option,
      CellDiffOption::ForcedWidth(NonZeroU16::new(25).unwrap())
    );

    // centered: as many blank cells on each side up to the box borders, ±1; the line is
    // "Like macmon? Support it: " (25 cells) before the link (25 cells)
    let (x, y) = ((at % 200) as u16, (at / 200) as u16);
    let blank = |x: u16| buf[(x, y)].symbol() == " ";
    let left = (0..x - 25).rev().take_while(|&x| blank(x)).count();
    let right = (x + 25..200).take_while(|&x| blank(x)).count();
    assert!(left.abs_diff(right) <= 1, "{left} blank cells on the left, {right} on the right");

    // still whole in a 60 cells window; cut in a narrower one: plain text, no link
    let buf = render_buffer(&mut app, 60, 60);
    assert!(buf.content.iter().any(|cell| cell.symbol() == link));
    let buf = render_buffer(&mut app, 40, 60);
    assert!(screen_text(&buf).contains("Like macmon"));
    assert!(!buf.content.iter().any(|cell| cell.symbol().contains("\x1b]8")));
  }

  #[test]
  fn help_releases_the_mouse_for_its_link() {
    let mut app = with_procs(test_app(), varied_procs());
    assert!(app.wants_mouse());
    assert!(app.handle_key(key('?')).is_continue());
    assert!(!app.wants_mouse());

    // a click on the way when capture turned off doesn't reach the list under the help
    click(&mut app, 10, PROC_Y + 3);
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    assert_eq!(app.proc_view.selected_pid(), None);
    assert!(app.wants_mouse());
  }

  #[test]
  fn typing_filter_ignores_global_keys() {
    let mut app = app_with_procs(varied_procs());
    assert!(app.handle_key(key('/')).is_continue());

    // only the filter keys on the bottom border: the arrows end the input as Enter does
    let footer = row(&render_buffer(&mut app, 200, 50), 49);
    assert!(footer.ends_with("─ Enter keep | Esc clear ─╯"), "{footer}");

    for c in ['q', 'v', 'r', 'p', '+', '-', 's', '?', 'c'] {
      assert_eq!(app.handle_key(key(c)), ControlFlow::Continue(()), "{c:?} while typing");
    }
    assert_eq!(app.proc_view.filter(), "qvrp+-s?c");
    assert_eq!((app.cfg.view_type, app.cfg.ratio_mode), (ViewType::Graph, RatioMode::Scaled));
    assert_eq!((app.cfg.interval(), app.cfg.show_procs), (1000, true));
    assert_eq!((app.cfg.proc_sort, app.help), (ProcSort::Cpu, None));

    // ctrl-c still quits; after Esc `q` quits again
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(app.handle_key(ctrl_c), ControlFlow::Break(()));
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    assert!(!app.proc_view.typing());
    assert_eq!(app.handle_key(key('q')), ControlFlow::Break(()));
  }

  #[test]
  fn focus_loss_and_clicks_end_typing_and_keep_the_filter() {
    let msec = RwLock::new(TUI_MIN_MS);
    let typing = |app: &mut App| {
      for c in "/saf".chars() {
        assert!(app.handle_key(key(c)).is_continue());
      }
      assert!(app.proc_view.typing());
    };

    // switching to another window
    let mut app = app_with_procs(varied_procs());
    typing(&mut app);
    assert!(app.handle_event(super::Event::FocusLost, &msec).is_continue());
    assert_eq!((app.proc_view.typing(), app.proc_view.filter()), (false, "saf"));
    assert_eq!(app.handle_key(key('q')), ControlFlow::Break(()));

    // a click, which also selects the row under it: Safari below the `saf` total and its line
    let mut app = app_with_procs(varied_procs());
    typing(&mut app);
    render_buffer(&mut app, 200, 50);
    click(&mut app, 10, PROC_Y + 4);
    assert_eq!((app.proc_view.typing(), app.proc_view.filter()), (false, "saf"));
    assert_eq!(app.proc_view.selected().map(|p| p.pid), Some(2301));
  }

  #[test]
  fn click_on_header_sorts_and_again_reverses() {
    use ProcSort::*;
    let file = TempConfig::new("click_on_header_sorts_and_again_reverses");
    let mut app = with_procs(saving_app(&file), varied_procs());
    let header = |app: &mut App| proc_row(&render_buffer(app, 200, 50), 1);

    // (header, sort key, its first direction, pids then, pids reversed): numbers sort largest
    // first, PIDs and text from the start
    let cases = [
      ("MEM", Mem, true, [2301, 631, 1], [1, 631, 2301]),
      ("TIME", Time, true, [631, 1, 2301], [2301, 1, 631]),
      ("PID", Pid, false, [1, 631, 2301], [2301, 631, 1]),
    ];
    for (column, sort, desc, first, reversed) in cases {
      let line = header(&mut app);
      click(&mut app, x_of(&line, column), PROC_Y + 1);
      assert_eq!((app.cfg.proc_sort, app.cfg.proc_sort_desc), (sort, desc), "{column}");
      assert_eq!(shown_pids(&app), first, "{column}");

      // again, on the arrow this time: the whole header cell counts
      let line = header(&mut app);
      click(&mut app, x_of(&line, column) + column.len() as u16 + 1, PROC_Y + 1);
      assert_eq!((app.cfg.proc_sort, app.cfg.proc_sort_desc), (sort, !desc), "{column}");
      assert_eq!(shown_pids(&app), reversed, "{column}");
      // saved like `s` / `S`
      assert_eq!(file.saved()["proc_sort"], format!("{sort:?}"), "{column}");
      assert_eq!(file.saved()["proc_sort_desc"], !desc, "{column}");
    }
  }

  #[test]
  fn click_on_row_selects_and_again_clears() {
    let mut app = app_with_procs(varied_procs()); // [631, 2301, 1]
    render_buffer(&mut app, 200, 50);

    // anywhere across the row, the blank cells at the borders too
    for (x, row, pid) in [(100, 1, 2301), (1, 2, 1), (198, 0, 631)] {
      click(&mut app, x, PROC_Y + 2 + row);
      assert_eq!(app.proc_view.selected_pid(), Some(pid), "x {x}, row {row}");
    }

    // blank rows below the last process keep the selection, the selected row clears it
    click(&mut app, 100, PROC_Y + 10);
    assert_eq!(app.proc_view.selected_pid(), Some(631));
    click(&mut app, 30, PROC_Y + 2);
    assert_eq!(app.proc_view.selected_pid(), None);
  }

  #[test]
  fn wheel_scrolls_and_moves_the_selection() {
    use MouseEventKind::{ScrollDown, ScrollUp};
    let mut app = hundred_procs_app();
    let wheel = |app: &mut App, kind| app.handle_mouse(mouse(kind, 100, PROC_Y + 10));
    let top = |app: &mut App| proc_row(&render_buffer(app, 200, 50), 2);

    // without a selection it only scrolls; a click selects the row on screen
    wheel(&mut app, ScrollDown);
    wheel(&mut app, ScrollDown);
    assert!(top(&mut app).contains(" proc6 "), "{}", top(&mut app));
    click(&mut app, 50, PROC_Y + 2);
    assert_eq!(app.proc_view.selected_pid(), Some(1006));

    // with one, the selection moves along and keeps its place on screen
    wheel(&mut app, ScrollDown);
    assert_eq!(app.proc_view.selected_pid(), Some(1009));
    assert!(top(&mut app).contains(" proc9 "), "{}", top(&mut app));
    wheel(&mut app, ScrollUp);
    assert_eq!(app.proc_view.selected_pid(), Some(1006));

    // the wheel over the metrics box doesn't move the list
    app.handle_mouse(mouse(ScrollUp, 100, 3));
    assert_eq!(app.proc_view.selected_pid(), Some(1006));
  }

  #[test]
  fn a_scrollbar_on_the_right_border_shows_where_the_rows_on_screen_are() {
    // Disk leaves 24 process rows: a 22-cell track has a five-cell thumb, with arrows at its ends.
    let mut app = hundred_procs_app();
    let border = |app: &mut App| {
      let buf = render_buffer(app, 200, 50);
      (PROC_Y + 1..50).map(|y| buf[(199, y)].symbol().to_string()).collect::<String>()
    };
    let bar = |above: usize, below: usize| {
      format!("│↑{}{}{}↓╯", "│".repeat(above), "┃".repeat(5), "│".repeat(below))
    };
    assert_eq!(app.layout(Rect::new(0, 0, 200, 50)).proc.unwrap(), Rect::new(0, PROC_Y, 200, 27));
    assert_eq!(border(&mut app), bar(0, 17));
    // Scrolled to row 36 of the 76 it can start at, then to the end.
    for _ in 0..12 {
      app.handle_mouse(mouse(MouseEventKind::ScrollDown, 100, PROC_Y + 10));
    }
    assert_eq!(border(&mut app), bar(8, 9));
    assert!(press(&mut app, KeyCode::End).is_continue());
    assert_eq!(border(&mut app), bar(17, 0));
    // the arrows in the border color, the thumb in the text color
    let buf = render_buffer(&mut app, 200, 50);
    let fg = |y: u16| buf[(199, PROC_Y + y)].fg;
    assert_eq!([fg(2), fg(24), fg(25)], [theme::BORDER, theme::TEXT, theme::BORDER]);

    // the 11 rows of `proc9` fit: the plain border
    for c in "/proc9".chars() {
      assert!(app.handle_key(key(c)).is_continue());
    }
    assert_eq!(border(&mut app), format!("{}╯", "│".repeat(25)));

    // in any window the box keeps its corners
    let widths = [1, 2, 3, 5, 10, 20, 40, 60, 80, 100, 119];
    for (width, height) in widths.into_iter().flat_map(|w| (1..40).map(move |h| (w, h))) {
      let mut app = hundred_procs_app();
      let buf = render_buffer(&mut app, width, height);
      let Some(r) = app.layout(buf.area).proc.filter(|r| r.width >= 2 && r.height >= 2) else {
        continue;
      };
      let (right, bottom) = (r.right() - 1, r.bottom() - 1);
      let corners = [(right, r.y, "╮"), (right, bottom, "╯")];
      for (x, y, corner) in corners {
        assert_eq!(buf[(x, y)].symbol(), corner, "{width}x{height}");
      }
    }
  }

  #[test]
  fn mouse_does_nothing_while_process_list_hidden() {
    let mut app = app_with_procs(varied_procs());
    let mem = (x_of(&proc_row(&render_buffer(&mut app, 200, 50), 1), "MEM"), PROC_Y + 1);
    let try_all = |app: &mut App| {
      for (x, y) in [mem, (100, PROC_Y + 2)] {
        click(app, x, y);
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, x, y));
      }
      assert_eq!((app.cfg.proc_sort, app.proc_view.selected_pid()), (ProcSort::Cpu, None));
    };

    // hidden with `p`, then auto-hidden in a small window
    assert!(app.handle_key(key('p')).is_continue());
    render_buffer(&mut app, 200, 50);
    try_all(&mut app);
    assert!(app.handle_key(key('p')).is_continue());
    let mut app = with_procs(app, varied_procs());
    render_buffer(&mut app, 200, 50);
    render_buffer(&mut app, 60, 12);
    try_all(&mut app);

    // back on screen, the same click sorts again
    let mut app = with_procs(app, varied_procs());
    render_buffer(&mut app, 200, 50);
    click(&mut app, mem.0, mem.1);
    assert_eq!(app.cfg.proc_sort, ProcSort::Mem);
  }

  #[test]
  fn compact_advanced_process_summary_click_restores_focus_without_toggling_preferences() {
    use super::fan_protocol::Capabilities;

    for native in [false, true] {
      let mut app = test_app_with(|metrics| {
        metrics.fans = ["fan0", "fan1"]
          .map(|name| FanMetric { name: name.into(), rpm: 1800, max_rpm: None })
          .into();
      });
      app.cell_pixels = Some((9, 18));
      app.capabilities = native.then_some(Capabilities {
        foreground: [230; 3],
        background: [20; 3],
        accent: None,
        cell_pixels: (9, 18),
      });
      let mut app = with_procs(app, varied_procs());
      assert!(press(&mut app, KeyCode::Down).is_continue());
      for disk_row in [0, 1] {
        for process_row in [0, 1, 2] {
          let buf = render_buffer(&mut app, 80, 24);
          assert_eq!(app.placements.len(), 2);
          let process = app.layout(buf.area).proc.unwrap();
          assert_eq!(process, Rect::new(0, 21, 80, 3));
          let disk = app.legacy_layout(buf.area).2.unwrap();
          assert_eq!(disk, Rect::new(0, 18, 80, 3));
          click(&mut app, disk.x + 2, disk.y + disk_row);
          assert_eq!(app.panels.focus, super::Panel::Disk);
          assert!(app.panels_legacy());
          let choices = (app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs);
          let showing = app.procs_shown.showing();
          let selected = app.proc_view.selected_pid();
          assert!(showing.is_some());
          render_buffer(&mut app, 80, 24);
          click(&mut app, process.x + 2, process.y + process_row);
          assert_eq!(app.panels.focus, super::Panel::Processes);
          assert!(app.panels_legacy());
          assert_eq!((app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs), choices);
          assert_eq!(app.procs_shown.showing(), showing);
          assert_eq!(app.proc_view.selected_pid(), selected);
          assert!(press(&mut app, KeyCode::Char('f')).is_continue());
          let full = render_buffer(&mut app, 80, 24);
          assert!(app.panels.fullscreen && app.panels.focus == super::Panel::Processes);
          assert!(screen_text(&full).contains("WindowServer"));
          assert!(app.placements.is_empty());
          assert_eq!((app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs), choices);
          assert_eq!(app.procs_shown.showing(), showing);
          assert!(press(&mut app, KeyCode::Esc).is_continue());
          render_buffer(&mut app, 80, 24);
          assert_eq!(app.placements.len(), 2);
        }
      }
    }
  }

  #[test]
  fn compact_overview_keeps_compute_network_memory_cooling_disk_and_all_top_five_processes() {
    let mut app = network_app();
    app.cfg.panel_details = [false; 6];
    app.memory_activity = MemoryActivity {
      pressure: Some(macmon::MemoryPressure::Warning),
      swap_in_bytes_per_sec: Some(1024.0),
      swap_out_bytes_per_sec: Some(2048.0),
    };
    app.thermal_state = Some(ThermalState::Fair);
    app
      .temperatures
      .push(Vec::new(), &TempMetrics { cpu_temp_avg: Some(45.0), gpu_temp_avg: Some(40.0) });
    app.disks = Some(vec![DiskMetric {
      id: "physical-0".into(),
      name: "disk0".into(),
      read_bytes_per_sec: Some(12.3 * 1024.0 * 1024.0),
      ..Default::default()
    }]);
    let processes = (0..12)
      .map(|index| {
        let mut process = test_procs()[1].clone();
        process.pid = 1000 + index;
        process.name = format!("worker{index}");
        process.cpu_pct = index as f32;
        process
      })
      .collect();
    let mut app = with_procs(app, processes);
    let text = render_to_string(&mut app, 80, 24);
    for expected in [
      "CPU Weighted 59.5%",
      "GPU Weighted 23.0%",
      "OS pressure Warning",
      "Swap in  1.0 KiB/s",
      "Swap out 2.0 KiB/s",
      "4 observed · 2 traffic · 3 pending",
      "Auto · en0",
      "1.0 MiB/s",
      "OS thermal Fair",
      "1200 rpm",
      "7 Disk",
      "disk0",
      "top 5 / 12",
      "worker11",
      "worker7",
    ] {
      assert!(text.contains(expected), "missing {expected}: {text}");
    }
    assert!(!text.contains("worker6"));
    assert!(app.procs_shown.showing().is_some());
  }

  #[test]
  fn legacy_disk_then_compute_or_network_click_focuses_full_details_without_changing_preferences() {
    for native in [false, true] {
      for width in [120, 140] {
        for panel in [Panel::Compute, Panel::Network] {
          let mut app = network_app();
          let fans =
            ["fan0", "fan1"].map(|name| FanMetric { name: name.into(), rpm: 1800, max_rpm: None });
          app.cooling.sync(&fans);
          app.fans.push(fans.into());
          app.cell_pixels = Some((9, 18));
          app.capabilities = native.then_some(Capabilities {
            foreground: [230; 3],
            background: [20; 3],
            accent: None,
            cell_pixels: (9, 18),
          });
          let mut app = with_procs(app, varied_procs());
          render_buffer(&mut app, width, 40);
          let disk = app.legacy_layout(Rect::new(0, 0, width, 40)).2.unwrap();
          click(&mut app, disk.x + 2, disk.y);
          let choices = (app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs);
          let session = app.procs_shown.showing();
          let selected = app.proc_view.selected_pid();
          render_buffer(&mut app, width, 40);
          let target = app.panels.targets.iter().find(|(kind, _)| *kind == panel).unwrap().1;
          click(&mut app, target.x + 2, target.y);
          assert_eq!(app.panels.focus, panel);
          assert!(app.panels_legacy());
          assert_eq!((app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs), choices);
          assert_eq!(app.procs_shown.showing(), session);
          assert_eq!(app.proc_view.selected_pid(), selected);
          assert!(press(&mut app, KeyCode::Char('f')).is_continue());
          let full = render_to_string(&mut app, width, 40);
          assert!(app.panels.fullscreen && app.panels.focus == panel);
          if panel == Panel::Compute {
            assert!(full.contains("Die 0 / Core 0"));
          } else {
            assert!(
              full.contains("RX total") && full.contains("TX total") && full.contains("awdl0")
            );
          }
          assert!(app.placements.is_empty());
          assert!(press(&mut app, KeyCode::Esc).is_continue());
          let buffer = render_buffer(&mut app, width, 40);
          assert_eq!(app.placements.len(), 2);
          assert_eq!(app.next_fan_placements(buffer.area), app.placements);
          assert_eq!((app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs), choices);
          assert_eq!(app.procs_shown.showing(), session);
        }
      }
    }
  }

  #[test]
  fn renders_every_box_at_any_size() {
    use Metric::*;
    let every_box = [Cluster(0), Cluster(1), Gpu, Ram, CpuPower, GpuPower, AnePower, TotalPower];
    let sizes = [
      (400, 120),
      (200, 50),
      (80, 24),
      (60, 15),
      (60, 12),
      (30, 8),
      (5, 3),
      (1, 1),
      (5, 0),
      (0, 5),
    ];
    for (width, height) in sizes {
      let bare = test_app_with(|m| {
        m.memory.swap_total = 0;
        m.fans.clear();
        m.sys_power = 0.0;
      });
      // with every sensor, without swap, fans and system power, and before the first sample
      for (i, mut app) in [test_app(), bare, App::default()].into_iter().enumerate() {
        app.cfg.panel_details = [true; 6];
        app.proc_view.set_procs(varied_procs());
        let buf = render_buffer(&mut app, width, height);
        let plan = app.layout(buf.area);
        let ctx = format!("app {i} at {width}x{height}");
        if i < 2 && height >= 8 {
          let boxes: Vec<Metric> = plan.boxes.iter().map(|(metric, _)| *metric).collect();
          let expected = if plan.compute.is_some() { &every_box[..4] } else { &every_box[..] };
          assert_eq!(boxes, expected, "{ctx}");
        }

        // every box drawn where the layout puts it: no title, summary, hint, graph or table cell
        // lands on a corner
        let boxes = plan
          .top
          .into_iter()
          .chain(plan.proc)
          .chain(plan.network)
          .chain(plan.compute)
          .chain(plan.telemetry)
          .chain(plan.boxes.iter().map(|b| b.1));
        for r in boxes.filter(|r| r.width >= 2 && r.height >= 2) {
          let (right, bottom) = (r.right() - 1, r.bottom() - 1);
          let corners =
            [(r.x, r.y, "╭"), (right, r.y, "╮"), (r.x, bottom, "╰"), (right, bottom, "╯")];
          for (x, y, corner) in corners {
            assert_eq!(buf[(x, y)].symbol(), corner, "{ctx}: {r:?}");
          }
        }
      }
    }
  }

  /// Full box titles of `test_metrics`: the original format without the RAM total and without
  /// alignment padding.
  const TITLES: [&str; 8] = [
    "E-CPU 42% @ 1800 MHz",
    "P-CPU 77% @ 3200 MHz",
    "GPU 23% @ 1400 MHz",
    "RAM 20.00 GB (55.6%) · SWAP 1.00 / 2.0 GB",
    "CPU 4.50W (4.50, 4.50)",
    "GPU 2.00W (2.00, 2.00)",
    "ANE 0.10W (0.10, 0.10)",
    "Total 12.00W (12.00, 12.00)",
  ];

  /// Top border of the metric box `metric` in a rendered frame.
  fn box_top(app: &App, buf: &Buffer, metric: Metric) -> String {
    box_row(app, buf, metric, false)
  }

  /// Top or bottom border of the metric box `metric` in a rendered frame.
  fn box_row(app: &App, buf: &Buffer, metric: Metric, bottom: bool) -> String {
    let boxes = app.layout(buf.area).boxes;
    let (_, area) = boxes.into_iter().find(|(m, _)| *m == metric).expect("metric box");
    let y = if bottom { area.bottom() - 1 } else { area.y };
    (area.left()..area.right()).map(|x| buf[(x, y)].symbol()).collect()
  }

  #[test]
  fn renders_three_cpu_tiers() {
    // M6 of issue #80: 6E + 4P + 2S
    let tier =
      |label: &str, cores| CpuTierInfo { label: label.into(), cores, freqs: vec![800, 4800] };
    let soc = SocInfo {
      chip_name: "Apple M6".to_string(),
      memory_gb: 32,
      cpu_tiers: vec![tier("E", 6), tier("P", 4), tier("S", 2)],
      gpu_cores: 12,
      ..Default::default()
    };
    let mut cfg = Config::default();
    cfg.panel_details = [true; 6];
    let mut app = App::from_parts(soc, cfg);
    let cpu_tiers = vec![
      cpu_tier("E", 6, 2940, 0.71, 0.71),
      cpu_tier("P", 4, 2394, 0.25, 0.25),
      cpu_tier("S", 2, 4776, 0.5, 0.5),
    ];
    app.update_metrics(Metrics { cpu_tiers, ..test_metrics() });

    let buf = render_buffer(&mut app, 200, 50);
    assert!(
      row(&buf, 0).starts_with("╭─ MACMON / Apple M6 (6E+4P+2S+12GPU 32GB) ─"),
      "{}",
      row(&buf, 0)
    );
    let screen = screen_text(&buf);
    for title in ["E-CPU 71% @ 2940 MHz", "P-CPU 25% @ 2394 MHz", "S-CPU 50% @ 4776 MHz"] {
      assert!(screen.contains(&format!("╭─ {title} ─")), "missing {title}");
    }
  }

  #[test]
  fn renders_a_single_cpu_tier_without_frequencies() {
    // a macOS VM: one perflevel, no frequency tables, no GPU cores
    let tier = CpuTierInfo { label: "_".into(), cores: 4, freqs: vec![] };
    let soc = SocInfo {
      chip_name: "Apple M2 (Virtual)".to_string(),
      memory_gb: 8,
      cpu_tiers: vec![tier],
      vm: true,
      ..Default::default()
    };
    let mut cfg = Config::default();
    cfg.panel_details = [true; 6];
    cfg.proc_grouped = false;
    let mut app = App::from_parts(soc, cfg);
    let metrics = Metrics {
      cpu_active_ratio: 0.63,
      cpu_tiers: vec![cpu_tier("_", 4, 0, 0.63, 0.63)],
      ..Default::default()
    };
    app.update_metrics(Metrics { memory: test_metrics().memory, ..metrics });
    // own processes have an energy counter, but it does not move in a VM; launchd has none
    let app = &mut with_procs(app, varied_procs());

    let buf = render_buffer(app, 200, 50);
    assert!(
      row(&buf, 0).starts_with("╭─ MACMON / Apple M2 (Virtual) (4CPU 8GB) ─"),
      "{}",
      row(&buf, 0)
    );
    let screen = screen_text(&buf);
    for title in ["CPU Active 63% ─", "GPU Unavailable ─"] {
      assert!(screen.contains(&format!("╭─ {title}")), "missing {title}");
    }
    assert!(!screen.contains("MHz") && !screen.contains("_-CPU"));

    // No power row: CPU, GPU and RAM fill the graph area above the network table.
    let boxes = app.layout(buf.area).boxes;
    let rows = boxes.iter().map(|(m, r)| (*m, r.y, r.height)).collect::<Vec<_>>();
    assert_eq!(rows, [(Metric::Cluster(0), 1, 12), (Metric::Gpu, 1, 12), (Metric::Ram, 1, 12)]);
    assert!(!screen.contains("0.00W") && !screen.contains("ANE"), "{screen}");
    assert!(proc_row(&buf, 0).starts_with("╭─ proc 3 "), "{}", proc_row(&buf, 0));
    // POWER reads `-` for every process, without the note on own processes
    for y in [2, 3, 4] {
      let words = proc_row(&buf, y).split_whitespace().map(str::to_string).collect::<Vec<_>>();
      assert_eq!(words[words.len() - 2], "-", "{words:?}");
    }
    assert!(!row(&buf, 49).contains("POWER"), "{}", row(&buf, 49));
  }

  #[test]
  fn only_a_vm_drops_the_power_row_and_process_power() {
    // processes sampled before the first metrics sample: the chip already tells a VM
    for (vm, boxes, power, note) in [(false, 4, "1.50W", true), (true, 4, "-", false)] {
      let soc = SocInfo { vm, ..test_soc() };
      let mut cfg = Config::default();
      cfg.panel_details = [true; 6];
      cfg.proc_grouped = false;
      let app = &mut with_procs(App::from_parts(soc, cfg), varied_procs());
      let buf = render_buffer(app, 200, 50);
      assert_eq!(app.layout(buf.area).boxes.len(), boxes, "vm {vm}");
      assert_eq!(app.layout(buf.area).telemetry.is_some(), !vm, "vm {vm}");
      let words = proc_row(&buf, 2).split_whitespace().map(str::to_string).collect::<Vec<_>>();
      assert_eq!((words[2].as_str(), words[8].as_str()), ("WindowServer", power));
      assert_eq!(row(&buf, 49).contains("POWER: own processes only"), note);
    }
  }

  #[test]
  fn renders_original_titles() {
    let mut app = test_app();
    let buf = render_buffer(&mut app, 200, 24);
    let screen = screen_text(&buf);
    for title in TITLES {
      assert!(screen.contains(&format!("╭─ {title} ─")), "missing {title}");
    }
    // the chip with its core counts left on the metrics box, the version right
    let version = format!("─ v{} ─╮", env!("CARGO_PKG_VERSION"));
    let top = row(&buf, 0);
    assert!(
      top.starts_with("╭─ MACMON / Apple M3 Pro (6E+6P+18GPU 36GB) ─") && top.ends_with(&version)
    );
    // whole-degree temperatures right on the CPU / GPU power boxes, none for ANE
    assert!(box_top(&app, &buf, Metric::CpuPower).ends_with("─ 45°C ─╮"));
    assert!(box_top(&app, &buf, Metric::GpuPower).ends_with("─ 40°C ─╮"));
    assert!(box_top(&app, &buf, Metric::AnePower).ends_with("───╮"));
    // nothing right on the total power box; no summary on the bottom border of the metrics box
    assert!(box_top(&app, &buf, Metric::TotalPower).ends_with("───╮"));
    assert_eq!(
      row(&buf, app.layout(buf.area).top.unwrap().bottom() - 1),
      format!("╰{}╯", "─".repeat(198))
    );
  }

  #[test]
  fn wide_console_groups_real_values_and_keeps_gauge_and_sensor_fallbacks() {
    for view in [ViewType::Graph, ViewType::Gauge] {
      let mut app = network_app();
      app.cfg.view_type = view;
      let buf = render_buffer(&mut app, 100, 30);
      let plan = app.layout(buf.area);
      let screen = screen_text(&buf);
      for label in [
        "Compute",
        "Memory 56%",
        "20.00 / 36.0 GiB",
        "Power",
        "Total 12.00 W",
        "Temperature",
        "45°C",
        "40°C",
        "╋ 1200 rpm",
        "Network",
        "proc",
      ] {
        assert!(screen.contains(label), "missing {label}: {screen}");
      }
      assert!(row(&buf, plan.compute.unwrap().y).contains(if view == ViewType::Gauge {
        "gauge"
      } else {
        "history"
      }));
      let memory = plan.boxes.last().unwrap().1.inner(Margin::new(1, 1));
      assert_eq!(buf[(memory.x, memory.y)].fg, theme::MEMORY);
      assert!(buf[(memory.x, memory.y)].modifier.contains(Modifier::BOLD));
      if view == ViewType::Gauge {
        assert_eq!(buf[(memory.x, memory.y + 1)].symbol(), "█");
      }

      // The ledger follows the existing first-zero system-sensor fallback and leaves missing
      // temperatures absent rather than inventing a zero reading.
      app.update_metrics(Metrics { sys_power: 0.0, ..test_metrics() });
      let buf = render_buffer(&mut app, 100, 30);
      let screen = screen_text(&buf);
      assert!(screen.contains("CPU+GPU+ANE 6.60 W"), "{screen}");
      assert!(!screen.contains("Total 12.00 W"));
      let mut missing = test_app_with(|m| m.temp = TempMetrics::default());
      let buf = render_buffer(&mut missing, 100, 30);
      assert!(!screen_text(&buf).contains("°C"));
      let area = missing.layout(buf.area).telemetry.unwrap();
      assert!(row(&buf, area.y + 5).contains('—') && row(&buf, area.y + 6).contains('—'));
    }
  }

  #[test]
  fn battery_does_not_clip_existing_legacy_temperatures_or_network() {
    let battery = crate::battery::Snapshot {
      state: crate::battery::State::Available,
      percent: Some(81.0),
      age_ms: Some(0),
      ..Default::default()
    };
    for (width, height) in [(100, 30), (120, 30), (100, 40)] {
      let mut app = network_app();
      app.battery = Some(battery.clone());
      let screen = screen_text(&render_buffer(&mut app, width, height));
      for expected in ["Battery", "81%", "3/f", "45°C", "40°C", "Network"] {
        assert!(screen.contains(expected), "missing {expected} at {width}x{height}: {screen}");
      }
    }
  }

  #[test]
  fn legacy_battery_labels_preserve_availability_in_compact_and_wide_ledgers() {
    use crate::battery::{Snapshot, State};
    for (state, age, expected) in [
      (State::Available, Some(0), "81%"),
      (State::Available, Some(60_001), "stale"),
      (State::Absent, Some(0), "No battery"),
      (State::Unavailable, Some(0), "N/A"),
      (State::Unavailable, None, "N/A"),
    ] {
      for (width, height) in [(100, 30), (120, 80)] {
        let mut app = network_app();
        app.battery =
          Some(Snapshot { state, age_ms: age, percent: Some(81.0), ..Default::default() });
        let buffer = render_buffer(&mut app, width, height);
        let area = app.layout(buffer.area).telemetry.unwrap();
        assert_eq!(area.inner(Margin::new(1, 1)).height >= 7, height == 80);
        let screen = screen_text(&buffer);
        assert!(screen.contains(expected), "missing {expected} at {width}x{height}: {screen}");
        if expected != "81%" {
          assert!(!screen.contains("81%"), "retained percentage looked current: {screen}");
        }
        for existing in ["45°C", "40°C", "Network"] {
          assert!(screen.contains(existing), "missing {existing}: {screen}");
        }
      }
    }
  }

  #[test]
  fn hardware_header_drops_complete_components_at_narrow_widths() {
    let mut app = test_app();
    for width in [200, 80, 60, 45, 30, 18, 8] {
      let buf = render_buffer(&mut app, width, 50);
      let top = row(&buf, 0);
      assert_eq!(top.contains('('), top.contains("(6E+6P+18GPU 36GB)"), "{top}");
      if top.contains("MACMON") {
        assert!(top.contains("MACMON / Apple M3 Pro"), "{top}");
      }
      if width >= 18 {
        assert!(top.contains("Apple M3 Pro"), "{top}");
      }
    }
    let mut app = App::default();
    app.cfg.panel_details = [true; 6];
    let top = row(&render_buffer(&mut app, 80, 24), 0);
    assert!(top.contains("macmon") && !top.contains("macmon / macmon"), "{top}");
  }

  #[test]
  fn wide_network_tables_align_to_the_panel_and_keep_units_secondary() {
    let mut app = network_app();
    for width in [80, 120, 200] {
      let buf = render_buffer(&mut app, width, 50);
      let area = app.layout(buf.area).network.unwrap();
      let y = area.y + 2;
      let first = row(&buf, y);
      assert_eq!(x_of(&first, "en0"), area.x + 2);
      assert_eq!(x_of(&first, "1.0 GiB") + 7, area.right() - 2);
      let number = x_of(&first, "1.0 MiB/s");
      assert_eq!(buf[(number, y)].fg, theme::DOWNLOAD);
      assert!(buf[(number, y)].modifier.contains(Modifier::BOLD));
      let unit = number + 4;
      assert_eq!(buf[(unit, y)].fg, theme::DIM);
      assert!(!buf[(unit, y)].modifier.contains(Modifier::BOLD));
      let header = row(&buf, area.y + 1);
      assert_eq!(buf[(x_of(&header, "↓ RX/s"), area.y + 1)].fg, theme::DOWNLOAD);
      assert_eq!(buf[(x_of(&header, "↑ TX/s"), area.y + 1)].fg, theme::UPLOAD);
    }
  }

  #[test]
  fn fans_on_the_bottom_border_of_the_total_power_box() {
    let cases: [(&[u32], &str); 5] = [
      (&[1200], "─ ╋ 1200 rpm ─╯"),
      (&[1200, 1300], "─ ╋ 1200/1300 rpm ─╯"),
      (&[0, 1300], "─ ╋ 0/1300 rpm ─╯"),
      (&[0, 0], "─ ╋ 0/0 rpm ─╯"),
      (&[], "─────────────────────────╯"),
    ];
    for (rpms, end) in cases {
      let fan = |&rpm: &u32| FanMetric { name: "fan".to_string(), rpm, max_rpm: None };
      let mut app = test_app_with(|m| m.fans = rpms.iter().map(fan).collect());
      let buf = render_buffer(&mut app, 200, 24);
      let bottom = box_row(&app, &buf, Metric::TotalPower, true);
      assert!(bottom.starts_with("╰───") && bottom.ends_with(end), "{bottom}");
    }
  }

  #[test]
  fn total_power_falls_back_to_the_soc_sum_without_the_system_sensor() {
    // without the system power sensor and fans: CPU + GPU + ANE, nothing on the right
    let mut app = test_app_with(|m| {
      m.sys_power = 0.0;
      m.fans.clear();
    });
    let buf = render_buffer(&mut app, 200, 24);
    let top = box_top(&app, &buf, Metric::TotalPower);
    assert!(top.starts_with("╭─ Power 6.60W (6.60, 6.60) ───") && top.ends_with("───╮"), "{top}");

    // a sensor that stops reading falls back with its first zero sample
    let mut app = test_app();
    app.update_metrics(Metrics { sys_power: 0.0, ..test_metrics() });
    let buf = render_buffer(&mut app, 200, 24);
    let top = box_top(&app, &buf, Metric::TotalPower);
    assert!(top.starts_with("╭─ Power 6.60W (6.60, 6.60) ───"), "{top}");
  }

  #[test]
  fn narrow_power_titles_keep_whole_values_and_units() {
    let mut app = test_app_with(|m| {
      m.cpu_power = 7.43;
      m.gpu_power = 3.86;
      m.ane_power = 0.50;
      m.sys_power = 21.29;
    });
    let buf = render_buffer(&mut app, 60, 18);
    for (metric, title) in [
      (Metric::CpuPower, "CPU 7.4W"),
      (Metric::GpuPower, "GPU 3.86W"),
      (Metric::AnePower, "ANE 0.5W"),
      (Metric::TotalPower, "Total 21W"),
    ] {
      let top = box_top(&app, &buf, metric);
      assert!(top.contains(&format!(" {title} ")), "{top}");
    }
    let buf = render_buffer(&mut app, 58, 18);
    assert!(box_top(&app, &buf, Metric::TotalPower).contains(" Tot 21W "));
    assert!(box_top(&app, &buf, Metric::GpuPower).contains(" GPU 3.9W "));
    let buf = render_buffer(&mut app, 46, 18);
    for metric in [Metric::CpuPower, Metric::GpuPower, Metric::AnePower, Metric::TotalPower] {
      let top = box_top(&app, &buf, metric);
      assert!(!top.contains(|c: char| c.is_ascii_digit()), "{top}");
    }
  }

  #[test]
  fn ram_title_keeps_swap_as_long_as_it_fits_and_never_cuts_a_number() {
    const GIB: f64 = (1u64 << 30) as f64;
    // 16.81 of 24 GB RAM in use (70.0 %) and 2.37 of 3 GB swap (79.0 %), or no swap
    let ram_app = |swap: bool| {
      test_app_with(|m| {
        m.memory = MemMetrics {
          ram_total: 24 << 30,
          ram_usage: (16.81 * GIB) as u64,
          swap_total: if swap { 3 << 30 } else { 0 },
          swap_usage: if swap { (2.37 * GIB) as u64 } else { 0 },
        }
      })
    };
    // (box width, title): each from the width where it fits whole (its text + 6 cells); the swap
    // part drops whole, then the title
    let swap = [
      (47, "RAM 16.81 GB (70.0%) · SWAP 2.37 / 3.0 GB"),
      (46, "RAM 70% · SWAP 79%"),
      (24, "RAM 70% · SWAP 79%"),
      (23, "RAM 70% SW 79%"),
      (20, "RAM 70% SW 79%"),
      (19, "RAM 70%"),
      (13, "RAM 70%"),
      (12, ""),
    ];
    let no_swap = [(26, "RAM 16.81 GB (70.0%)"), (25, "RAM 70%"), (13, "RAM 70%"), (12, "")];

    for (has_swap, cases) in [(true, &swap[..]), (false, &no_swap[..])] {
      let mut app = ram_app(has_swap);
      for &(width, title) in cases {
        // the clusters, GPU and RAM boxes `width` cells each, side by side
        let buf = render_buffer(&mut app, width * 4 + 2, 24);
        let title = if title.is_empty() { String::new() } else { format!("─ {title} ") };
        let dashes = "─".repeat(usize::from(width) - 2 - title.chars().count());
        let top = box_top(&app, &buf, Metric::Ram);
        assert_eq!(top, format!("╭{title}{dashes}╮"), "swap {has_swap} at {width}");
      }
    }
  }

  #[test]
  fn proc_table_renders_rows() {
    let mut app = app_with_procs(varied_procs());
    let buf = render_buffer(&mut app, 200, 50);

    // the count and the filter and sort hints on the title (no `kill` without a selection), the
    // sort arrow by the sorted column
    let title = proc_row(&buf, 0);
    assert!(title.starts_with("╭─ proc 3 ─ / filter ─ sort ───"), "{title}");
    let header = proc_row(&buf, 1);
    assert!(header.starts_with("│   PID NAME "), "{header}");
    assert!(header.ends_with(" TIME CPU% ↓    MEM   GPU%   POWER │"), "{header}");

    // sorted by CPU, descending; numbers right-aligned, a dash for a missing power reading
    let words = |y| proc_row(&buf, y).split_whitespace().map(str::to_string).collect::<Vec<_>>();
    assert_eq!(
      words(2),
      ["│", "631", "WindowServer", "vlad", "2d05h", "25.0", "300M", "40.0", "1.50W", "│"]
    );
    let safari = ["│", "2301", "Safari", "vlad", "12:34.00", "12.0", "1.5G", "5.0", "0.80W", "│"];
    assert_eq!(words(3), safari);
    let launchd = ["│", "1", "launchd", "root", "3:25:07", "0.0", "20M", "0.0", "-", "│"];
    assert_eq!(words(4), launchd);
    let window_server = proc_row(&buf, 2);
    assert!(window_server.ends_with("   2d05h   25.0   300M   40.0   1.50W │"), "{window_server}");

    // load values on the gradient
    let cpu = x_of(&proc_row(&buf, 2), "25.0");
    assert_eq!(buf[(cpu, PROC_Y + 2)].fg, gradient(0.25));
    assert!(buf[(cpu, PROC_Y + 2)].modifier.contains(Modifier::BOLD));
    let body = proc_row(&buf, 2);
    let name = x_of(&body, "WindowServer");
    assert!(buf[(name, PROC_Y + 2)].modifier.contains(Modifier::BOLD));
    for metadata in ["631", "vlad"] {
      assert_eq!(buf[(x_of(&body, metadata), PROC_Y + 2)].fg, theme::DIM);
    }
  }

  #[test]
  fn info_finder_kill_are_on_the_process_title_with_a_selection_while_not_typing() {
    let title = |app: &mut App, width| {
      let buf = render_buffer(app, width, 50);
      row(&buf, app.layout(buf.area).proc.unwrap().y)
    };
    let mut app = app_with_procs(varied_procs()); // [631, 2301, 1]
    assert!(!title(&mut app, 200).contains("kill"), "no selection");
    assert!(press(&mut app, KeyCode::Down).is_continue());
    let wide = title(&mut app, 200);
    assert!(wide.starts_with("╭─ proc 3 ─ / filter ─ sort ───"), "{wide}");
    assert!(wide.ends_with("─ info | finder | copy | kill ─╮"), "{wide}");
    // section name emphasized, count secondary, hint keys cyan and labels faint
    let buf = render_buffer(&mut app, 200, 50);
    let style = |text| {
      let cell = &buf[(x_of(&wide, text), PROC_Y)];
      (cell.fg, cell.modifier)
    };
    let (bold, plain) = ((theme::SECTION, Modifier::BOLD), (theme::DIM, Modifier::empty()));
    let (cyan, faint) = ((theme::KEY, Modifier::empty()), (theme::TEXT, Modifier::DIM));
    let sep = (theme::DIM, Modifier::empty());
    let cells = ["proc", " 3", "/ ", " filter", "sort", "ort", "info", "nfo", " | "];
    assert_eq!(cells.map(style), [bold, plain, cyan, faint, cyan, faint, cyan, faint, sep]);
    // `e` inside `finder`
    let cells = ["finder", "er | ", "r | ", "| copy", "copy", "opy", "| kill", "kill", "ill"];
    assert_eq!(cells.map(style), [faint, cyan, faint, sep, cyan, faint, sep, cyan, faint]);
    // on a narrow box they go first, all together
    let narrow = "╭─ proc 3 ─ / filter ─ sort ─ info | finder | copy | kill ─╮";
    assert_eq!(title(&mut app, 60), narrow);
    assert_eq!(title(&mut app, 59), format!("╭─ proc 3 ─ / filter ─ sort {}╮", "─".repeat(30)));

    // typing: keys are text, no hints; then a set filter with the selection in it
    for c in "/saf".chars() {
      assert!(app.handle_key(key(c)).is_continue());
    }
    let typing = title(&mut app, 200);
    assert!(typing.starts_with("╭─ proc 1/3 ─ /saf█ ───") && !typing.contains("sort"), "{typing}");
    assert!(!typing.contains("kill"), "{typing}");
    assert!(press(&mut app, KeyCode::Down).is_continue());
    let filtered = title(&mut app, 200);
    assert!(
      filtered.starts_with("╭─ proc 1/3 ─ /saf ─ sort ───")
        && filtered.ends_with(" info | finder | copy | kill ─╮")
    );
  }

  #[test]
  fn filter_terms_show_their_totals_above_the_processes() {
    let mut app = app_with_procs(varied_procs()); // [631, 2301, 1]
    for c in "/a, w".chars() {
      assert!(press(&mut app, KeyCode::Char(c)).is_continue());
    }
    let buf = render_buffer(&mut app, 200, 50);
    let words = |y| proc_row(&buf, y).split_whitespace().map(str::to_string).collect::<Vec<_>>();

    // sorted by CPU like the processes; `a`: Safari and launchd, whose missing power reading
    // makes the sum a lower bound
    assert_eq!(words(2), ["│", "×1", "w", "2d05h", "25.0", "300M", "40.0", "1.50W", "│"]);
    assert_eq!(words(3), ["│", "×2", "a", "3:37:41", "12.0", "1.5G", "5.0", "≥0.80W", "│"]);
    assert!(proc_row(&buf, 4).starts_with("│ ────"), "{}", proc_row(&buf, 4));
    assert_eq!(words(5)[1..3], ["631", "WindowServer"]);
    let total = x_of(&proc_row(&buf, 3), "×2");
    assert!(buf[(total, PROC_Y + 3)].modifier.contains(ratatui::style::Modifier::BOLD));

    // a click on the first process below the totals selects it
    click(&mut app, 10, PROC_Y + 5);
    assert_eq!(app.proc_view.selected().map(|p| p.pid), Some(631));
  }

  #[test]
  fn the_bottom_border_has_the_power_note_and_not_the_selected_process() {
    let bottom = |app: &mut App, width| row(&render_buffer(app, width, 50), 49);
    let mut app = app_with_procs(varied_procs()); // [631, 2301, 1]
    // a note on POWER, as launchd has no reading next to processes with one
    assert!(bottom(&mut app, 200).starts_with("╰─ POWER: own processes only ─"));
    // with a selection too: no PID or path
    assert!(press(&mut app, KeyCode::Down).is_continue());
    let shown = bottom(&mut app, 200);
    assert!(
      shown.starts_with("╰─ POWER: own processes only ─") && !shown.contains("631"),
      "{shown}"
    );
  }

  /// `app_with_procs` of `varied_procs` with WindowServer selected, killing through a fake with
  /// their processes.
  fn kill_app() -> (App, FakeSys) {
    let mut app = app_with_procs(varied_procs()); // [631, 2301, 1]
    let (kill, fake) = FakeSys::kill(&[1, 631, 2301]);
    app.kill = kill;
    assert!(press(&mut app, KeyCode::Down).is_continue());
    (app, fake)
  }

  #[test]
  fn k_opens_a_popup_and_t_kills_its_process() {
    let (mut app, fake) = kill_app();
    assert!(app.handle_key(key('k')).is_continue());
    // centered over the process box
    let buf = render_buffer(&mut app, 200, 50);
    let procs = app.layout(buf.area).proc.unwrap();
    let top = (procs.y..procs.bottom())
      .find(|&y| row(&buf, y).contains("╭─ Kill WindowServer? ──"))
      .unwrap();
    let bottom = (top + 1..procs.bottom()).find(|&y| row(&buf, y).contains('╰')).unwrap();
    assert!((top - procs.y).abs_diff(procs.bottom() - bottom - 1) <= 1);
    assert!(row(&buf, top + 2).contains("│  pid 631 · vlad "), "{}", row(&buf, top + 2));

    // a new sample without WindowServer drops the selection: `t` still kills the popup's process
    let mut procs = varied_procs();
    procs.remove(1);
    put_procs(&mut app, procs);
    assert_eq!(app.proc_view.selected_pid(), None);
    assert!(app.handle_key(key('t')).is_continue());
    assert!(!app.kill.is_open());
    assert_eq!(fake.calls(), [(631, 0), (631, libc::SIGTERM)]);
  }

  #[test]
  fn cached_frame_after_disconnect_cannot_reenable_actions_until_a_live_state_event() {
    use crate::source::ConnectionState;
    for disconnected in [ConnectionState::Disconnected, ConnectionState::Incompatible] {
      let (mut app, fake) = kill_app();
      let (commands, _receiver) = std::sync::mpsc::channel();
      let slot = std::sync::Arc::new(super::SourceSlot::default());
      let (tx, rx) = std::sync::mpsc::channel();
      app.source_commands = Some(commands);
      app.source_frames = Some(std::sync::Arc::clone(&slot));
      app.source_session = "fixture".into();
      app.source_state = Some(ConnectionState::Live);
      app.source_sampled = Some(Instant::now());
      let _ = press(&mut app, KeyCode::Char('k'));
      assert!(app.kill.is_open());
      let before = fake.calls();
      let interval = RwLock::new(1000);
      let _ = app.apply_event(Event::SourceState(disconnected), &interval).unwrap();
      assert!(!app.kill.is_open());
      assert!(slot.put(std::sync::Arc::new(crate::source::Frame::fixture(1, 1)), &tx));
      let _ = app.apply_event(rx.recv().unwrap(), &interval).unwrap();
      assert_eq!(app.source_state, Some(disconnected));
      assert!(!app.source_live());
      let _ = press(&mut app, KeyCode::Char('k'));
      assert!(!app.kill.is_open());
      assert_eq!(fake.calls(), before);
      let _ = app.apply_event(Event::SourceState(ConnectionState::Live), &interval).unwrap();
      assert!(app.source_live());
      let _ = press(&mut app, KeyCode::Char('k'));
      assert!(app.kill.is_open());
      assert_eq!(
        fake.calls().last(),
        Some(&(631, 0)),
        "only a fake permission probe, never a signal"
      );
    }
  }

  #[test]
  fn stale_shared_samples_cannot_confirm_an_existing_kill_popup_by_mouse_or_keyboard() {
    for transition in ["disconnect", "stale-tick", "stale-click", "stale-key"] {
      let (mut app, fake) = kill_app();
      let _ = press(&mut app, KeyCode::Char('k'));
      assert!(app.kill.is_open());
      let buf = render_buffer(&mut app, 160, 50);
      let y = (0..50).find(|&y| row(&buf, y).contains("[ Force kill ]")).unwrap();
      let x = x_of(&row(&buf, y), "[ Force kill ]");
      let before = fake.calls();
      let (commands, _receiver) = std::sync::mpsc::channel();
      app.source_commands = Some(commands);
      app.source_state = Some(crate::source::ConnectionState::Live);
      app.source_sampled = Some(Instant::now() - Duration::from_secs(40));
      app.source_fresh = true;
      let interval = RwLock::new(1000);
      match transition {
        "disconnect" => {
          let _ = app
            .apply_event(
              Event::SourceState(crate::source::ConnectionState::Disconnected),
              &interval,
            )
            .unwrap();
          assert!(!app.kill.is_open());
        }
        "stale-tick" => {
          let _ = app.apply_event(Event::Tick, &interval).unwrap();
          assert!(!app.kill.is_open());
        }
        "stale-key" => {
          let _ = press(&mut app, KeyCode::Char('f'));
        }
        _ => {}
      }
      click(&mut app, x, y);
      assert!(!app.kill.is_open(), "{transition}");
      assert_eq!(fake.calls(), before, "{transition}");
    }
  }

  #[test]
  fn q_closes_the_kill_popup_without_quitting() {
    let (mut app, fake) = kill_app();
    assert!(app.handle_key(key('k')).is_continue());
    assert!(app.handle_key(key('q')).is_continue());
    assert!(!app.kill.is_open());
    assert_eq!(fake.calls(), [(631, 0)]);
    // closed: `q` quits again
    assert!(app.handle_key(key('q')).is_break());
  }

  #[test]
  fn the_kill_popup_takes_clicks_on_its_buttons_and_closes_with_the_list() {
    let (mut app, fake) = kill_app();
    assert!(app.handle_key(key('k')).is_continue());
    let buf = render_buffer(&mut app, 200, 50);
    // a click on the list, the wheel and focus loss leave the popup and the list as they are
    click(&mut app, 10, PROC_Y + 3);
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, 100, PROC_Y + 10));
    assert!(app.handle_event(Event::FocusLost, &RwLock::new(TUI_MIN_MS)).is_continue());
    assert!(app.kill.is_open() && app.proc_view.selected_pid() == Some(631));

    let y = (0..50).find(|&y| row(&buf, y).contains("[ Force kill ]")).unwrap();
    click(&mut app, x_of(&row(&buf, y), "[ Force kill ]"), y);
    assert!(!app.kill.is_open());
    assert_eq!(fake.calls(), [(631, 0), (631, libc::SIGKILL)]);

    // Resizing does not silently dismiss a selected-process action.
    assert!(app.handle_key(key('k')).is_continue());
    drop(render_buffer(&mut app, 60, 12));
    assert!(app.kill.is_open());
  }

  /// `kill_app` with the cwd and a log file open in WindowServer.
  fn info_app() -> (App, FakeSys) {
    let (app, fake) = kill_app();
    let cwd = OpenFile { fd: None, kind: Kind::Cwd, text: "/".into(), mode: "" };
    let log =
      OpenFile { fd: Some(3), kind: Kind::File, text: "/var/log/system.log".into(), mode: "r-" };
    fake.0.borrow_mut().files.insert(631, Ok(vec![cwd, log]));
    (app, fake)
  }

  fn complete_info_fixture(app: &mut App) {
    app.info.as_mut().unwrap().refresh_fixture(&*app.kill.sys);
  }

  #[test]
  fn process_demand_tracks_visible_density_and_info_remains_detailed_over_every_panel() {
    let (mut app, _) = info_app();
    app.cfg.panel_details = [false; 6];
    assert_eq!(app.process_demand(), crate::source::ProcessDemand::Summary);
    app.cfg.panel_details[Panel::Processes as usize] = true;
    assert_eq!(app.process_demand(), crate::source::ProcessDemand::Details);
    app.unfocused = true;
    assert_eq!(app.process_demand(), crate::source::ProcessDemand::Summary);
    app.unfocused = false;
    app.panels.fullscreen = true;
    app.panels.focus = Panel::Compute;
    assert_eq!(app.process_demand(), crate::source::ProcessDemand::None);
    let proc = app.proc_view.procs().unwrap()[0].clone();
    app.info = Some(super::Info::new(&proc, 1));
    for panel in [
      Panel::Compute,
      Panel::Memory,
      Panel::Power,
      Panel::Network,
      Panel::Cooling,
      Panel::Processes,
      Panel::Disk,
    ] {
      app.panels.focus = panel;
      app.cfg.show_procs = false;
      assert_eq!(app.process_demand(), crate::source::ProcessDemand::Details);
    }
    app.info = None;
    assert_eq!(app.process_demand(), crate::source::ProcessDemand::None);
  }

  #[test]
  fn source_sessions_cancel_info_and_process_age_is_independent_of_system_freshness() {
    let (mut app, _) = info_app();
    assert!(app.handle_key(key('i')).is_continue());
    let request = app.info.as_ref().unwrap().request().unwrap();
    let mut frame = crate::source::Frame::fixture(1, 1);
    frame.session = "replacement-owner".into();
    app.apply_source(&frame);
    assert!(app.info.is_none());
    assert!(
      app
        .handle_event(
          Event::Info(super::info_worker::Completion {
            request,
            sampled: Instant::now(),
            files: Ok(vec![])
          }),
          &RwLock::new(TUI_MIN_MS)
        )
        .is_continue()
    );
    assert!(app.info.is_none());
    app.process_sampled = Some(Instant::now() - Duration::from_secs(7));
    app.process_state = Some(crate::source::ProcessState::Ready);
    app.process_interval_ms = 5000;
    assert!(app.process_status().unwrap().contains("7s old"));
    assert!(!app.process_status().unwrap().contains("stale"));
    app.process_state = Some(crate::source::ProcessState::Disabled);
    let status = app.process_status().unwrap();
    assert!(status.contains("paused") && status.contains("7s old"));
  }

  #[test]
  fn source_session_changes_release_info_demand_without_another_input_event() {
    use std::sync::{Arc, Mutex, mpsc};

    use crate::source::ProcessDemand;

    for (shown, unfocused, expected) in
      [(true, true, ProcessDemand::Summary), (false, false, ProcessDemand::None)]
    {
      let (mut app, _) = info_app();
      assert!(app.handle_key(key('i')).is_continue());
      app.cfg.show_procs = shown;
      app.unfocused = unfocused;
      app.source_session = "old-owner".into();
      let requested = Arc::new(Mutex::new(ProcessDemand::None));
      app.source_requested = Some(Arc::clone(&requested));
      app.sync_process_demand();
      assert_eq!(*requested.lock().unwrap(), ProcessDemand::Details);

      let slot = Arc::new(super::SourceSlot::default());
      let (tx, rx) = mpsc::channel();
      app.source_frames = Some(Arc::clone(&slot));
      let mut frame = crate::source::Frame::fixture(1, 1);
      frame.session = "replacement-owner".into();
      assert!(slot.put(Arc::new(frame), &tx));
      assert!(app.handle_event(rx.recv().unwrap(), &RwLock::new(TUI_MIN_MS)).is_continue());
      assert!(app.info.is_none());
      assert_eq!(app.source_demand, Some(expected));
      assert_eq!(*requested.lock().unwrap(), expected);
    }
  }

  #[test]
  fn info_refresh_is_explicit_and_closing_reopening_rejects_late_results() {
    let (mut app, _) = info_app();
    assert!(app.handle_key(key('i')).is_continue());
    assert!(app.info_worker.is_none()); // Unit tests never attach the native reader.
    let first = app.info.as_ref().unwrap().request().unwrap();
    let ratio = app.cfg.ratio_mode;
    assert!(app.handle_key(key('r')).is_continue());
    let next = app.info.as_ref().unwrap().request().unwrap();
    assert_ne!(first.generation, next.generation);
    assert_eq!(app.cfg.ratio_mode, ratio);
    assert!(app.handle_key(key('/')).is_continue() && app.handle_key(key('r')).is_continue());
    assert_eq!(app.info.as_ref().unwrap().request(), Some(next.clone()));
    assert!(press(&mut app, KeyCode::Enter).is_continue());
    assert!(app.handle_key(key('q')).is_continue() && app.handle_key(key('i')).is_continue());
    let current = app.info.as_ref().unwrap().request().unwrap();
    assert_ne!(current.generation, next.generation);
    let event = Event::Info(super::info_worker::Completion {
      request: next,
      sampled: Instant::now(),
      files: Ok(vec![]),
    });
    assert!(app.handle_event(event, &RwLock::new(TUI_MIN_MS)).is_continue());
    assert_eq!(app.info.as_ref().unwrap().request(), Some(current));
    assert!(render_to_string(&mut app, 200, 50).contains("Collecting"));
  }

  #[test]
  fn application_summaries_never_trigger_pid_actions_and_explicit_children_keep_existing_actions() {
    let (mut app, fake) = info_app();
    let mut procs = varied_procs();
    for proc in &mut procs {
      proc.meta.instance = format!("instance-{}", proc.pid);
      proc.meta.known = (true, true);
      if proc.pid > 100 {
        proc.meta.app = Some(crate::proc_groups::AppIdentity {
          id: "example-app".into(),
          name: "Example App".into(),
        });
      }
    }
    put_procs(&mut app, procs);
    assert!(app.handle_key(key('g')).is_continue());
    assert!(app.cfg.proc_grouped && app.proc_view.grouped);
    let _ = press(&mut app, KeyCode::Down);
    assert_eq!(app.proc_view.selected_pid(), None);
    for action in ['i', 'e', 'c', 'k'] {
      assert!(app.handle_key(key(action)).is_continue());
    }
    assert!(app.info.is_none() && !app.kill.is_open());
    assert!(fake.calls().is_empty());
    assert!(fake.0.borrow().revealed.is_empty() && fake.0.borrow().copied.is_empty());
    let _ = press(&mut app, KeyCode::Right);
    let _ = press(&mut app, KeyCode::Down);
    assert_eq!(app.proc_view.selected_pid(), Some(631));
    let _ = app.handle_key(key('i'));
    assert!(app.info.is_some());
    let _ = app.handle_key(key('g'));
    assert!(app.cfg.proc_grouped, "the info overlay owns its keys");
    let _ = app.handle_key(key('q'));
    let _ = app.handle_key(key('e'));
    let _ = app.handle_key(key('c'));
    assert_eq!(fake.0.borrow().revealed, [WINDOW_SERVER]);
    assert_eq!(fake.0.borrow().copied, [WINDOW_SERVER]);
    let _ = app.handle_key(key('k'));
    assert!(app.kill.is_open());
    let _ = app.handle_key(key('g'));
    assert!(app.cfg.proc_grouped, "the kill popup owns its keys");
    let _ = app.handle_key(key('t'));
    assert_eq!(fake.calls(), [(631, 0), (631, libc::SIGTERM)]);
    let _ = press(&mut app, KeyCode::Left);
    assert_eq!(app.proc_view.selected_pid(), None);
    let _ = app.handle_key(key('g'));
    assert!(!app.cfg.proc_grouped && app.proc_view.selected_pid().is_none());
  }

  #[test]
  fn grouping_keys_preserve_panel_preferences_and_sampling_in_compact_and_dual_fan_legacy_layouts()
  {
    for width in [80, 120, 140] {
      let mut app = test_app_with(|metrics| {
        metrics.fans = ["fan0", "fan1"]
          .map(|name| FanMetric { name: name.into(), rpm: 1800, max_rpm: None })
          .into();
      });
      app.cell_pixels = Some((9, 18));
      let mut procs = varied_procs();
      for proc in &mut procs {
        proc.meta.instance = format!("instance-{}", proc.pid);
        proc.meta.known = (true, true);
        if proc.pid > 100 {
          proc.meta.app = Some(crate::proc_groups::AppIdentity {
            id: "example-app".into(),
            name: "Example App".into(),
          });
        }
      }
      let mut app = with_procs(app, procs);
      let height = if width == 80 { 24 } else { 40 };
      render_buffer(&mut app, width, height);
      let showing = app.procs_shown.showing();
      let preferences = (app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs);
      let _ = app.handle_key(key('g'));
      let text = render_to_string(&mut app, width, height);
      assert_eq!(app.placements.len(), 2);
      assert!(text.contains("App totals"));
      assert_eq!(app.procs_shown.showing(), showing);
      let _ = app.handle_key(key('f'));
      let _ = press(&mut app, KeyCode::Down);
      let _ = press(&mut app, KeyCode::Right);
      let text = render_to_string(&mut app, width, height);
      assert!(text.contains("WindowServer") && text.contains("Safari"));
      let _ = app.handle_key(key('f'));
      render_buffer(&mut app, width, height);
      assert_eq!(app.placements.len(), 2);
      assert_eq!((app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs), preferences);
      assert_eq!(app.procs_shown.showing(), showing);
      let _ = app.handle_key(key('/'));
      let _ = app.handle_key(key('g'));
      assert_eq!(app.proc_view.filter(), "g");
      assert!(app.cfg.proc_grouped);
    }
  }

  #[test]
  fn fan_rate_keys_are_independent_of_pause_sampling_and_filter_or_overlay_input() {
    let mut app = app_with_procs(varied_procs());
    let interval = app.cfg.interval();
    for (event, expected) in [
      (key('A'), 60),
      (KeyEvent::new(KeyCode::Char('a'), KeyModifiers::SHIFT), 15),
      (KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT), 30),
    ] {
      let _ = app.handle_key(event);
      assert_eq!(app.cfg.fan_fps, expected);
      assert!(app.cfg.animate_fans);
    }
    let _ = app.handle_key(key('a'));
    let _ = app.handle_key(key('A'));
    assert_eq!(app.cfg.fan_fps, 60);
    assert!(!app.cfg.animate_fans);
    assert_eq!(app.cfg.interval(), interval);
    let _ = app.handle_key(key('/'));
    let _ = app.handle_key(key('A'));
    assert_eq!(app.proc_view.filter(), "A");
    assert_eq!(app.cfg.fan_fps, 60);
    let _ = press(&mut app, KeyCode::Enter);
    let _ = app.handle_key(key('?'));
    let _ = app.handle_key(key('A'));
    assert_eq!(app.cfg.fan_fps, 60);
    let _ = app.handle_key(key('q'));
    let _ = app.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::CONTROL));
    assert_eq!(app.cfg.fan_fps, 60);
    let (mut app, _) = info_app();
    let _ = app.handle_key(key('i'));
    let _ = app.handle_key(key('A'));
    assert_eq!(app.cfg.fan_fps, 30);
  }

  #[test]
  fn grouped_summary_clicks_select_roots_without_inheriting_hidden_child_actions() {
    let (mut app, fake) = info_app();
    let mut procs = varied_procs();
    for proc in &mut procs {
      proc.meta.instance = format!("instance-{}", proc.pid);
      proc.meta.known = (true, true);
      if proc.pid > 100 {
        proc.meta.app = Some(crate::proc_groups::AppIdentity {
          id: "example-app".into(),
          name: "Example App".into(),
        });
      }
    }
    let mut other = procs[2].clone();
    other.pid = 9000;
    other.name = "Other main".into();
    other.cpu_pct = 3.0;
    other.meta.instance = "other-instance".into();
    other.meta.app =
      Some(crate::proc_groups::AppIdentity { id: "other-app".into(), name: "Other App".into() });
    procs.push(other);
    put_procs(&mut app, procs.clone());
    let showing = app.procs_shown.showing();
    app.cfg.panel_details = [false; 6];
    let _ = app.handle_key(key('g'));
    let _ = app.handle_key(key('f'));
    let _ = press(&mut app, KeyCode::Down);
    let _ = press(&mut app, KeyCode::Right);
    let _ = press(&mut app, KeyCode::Down);
    assert_eq!(app.proc_view.selected_pid(), Some(631));
    let _ = app.handle_key(key('f'));
    let buf = render_buffer(&mut app, 80, 24);
    let proc =
      app.panels.targets.iter().find(|(panel, _)| *panel == super::Panel::Processes).unwrap().1;
    assert!(screen_text(&buf).contains("Other App"));
    // The second root follows two expanded children in the detail model.
    click(&mut app, proc.x + 10, proc.y + 3);
    assert!(app.proc_view.selected_application());
    assert_eq!(app.proc_view.selected_pid(), None);
    for action in ['i', 'e', 'c', 'k'] {
      let _ = app.handle_key(key(action));
    }
    assert!(app.info.is_none() && !app.kill.is_open());
    assert!(
      fake.calls().is_empty()
        && fake.0.borrow().revealed.is_empty()
        && fake.0.borrow().copied.is_empty()
    );
    let _ = press(&mut app, KeyCode::Right);
    assert!(app.panels.fullscreen);
    assert!(screen_text(&render_buffer(&mut app, 80, 24)).contains("Other main"));
    let _ = app.handle_key(key('f'));
    procs.last_mut().unwrap().cpu_pct = 500.0;
    put_procs(&mut app, procs);
    render_buffer(&mut app, 80, 24);
    click(&mut app, proc.x + 10, proc.y + 3); // after refresh the second root is Example App
    assert!(app.proc_view.selected_application() && app.proc_view.selected_pid().is_none());
    click(&mut app, proc.x + 10, proc.y + 4); // ungrouped launchd remains a real PID
    assert_eq!(app.proc_view.selected_pid(), Some(1));
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, proc.x + 10, proc.y + 3));
    assert!(app.panels.fullscreen);
    assert_eq!(app.cfg.panel_details, [false; 6]);
    assert_eq!(app.procs_shown.showing(), showing);
  }

  fn legacy_group_summary(rows: u16, native: bool) -> (App, FakeSys, Rect) {
    let (mut app, fake) = info_app();
    let _ = press(&mut app, KeyCode::Esc);
    let mut procs = varied_procs();
    for proc in &mut procs {
      proc.meta.instance = format!("instance-{}", proc.pid);
      proc.meta.known = (true, true);
      if proc.pid > 100 {
        proc.meta.app = Some(crate::proc_groups::AppIdentity {
          id: "example-app".into(),
          name: "Example App".into(),
        });
      }
    }
    app.update_metrics(Metrics {
      fans: ["fan0", "fan1"]
        .map(|name| FanMetric { name: name.into(), rpm: 1800, max_rpm: None })
        .into(),
      ..test_metrics()
    });
    app.cell_pixels = Some((9, 18));
    app.capabilities = native.then_some(Capabilities {
      foreground: [230; 3],
      background: [20; 3],
      accent: None,
      cell_pixels: (9, 18),
    });
    put_procs(&mut app, procs);
    let _ = app.handle_key(key('g'));
    let height = if rows == 3 { 24 } else { 24 + rows + u16::from(native) };
    let buf = render_buffer(&mut app, 80, height);
    let process = app.layout(buf.area).proc.unwrap();
    assert_eq!(process.height, rows, "native={native}, height={height}");
    assert_eq!(app.placements.len(), 2);
    assert!(app.panels_legacy());
    (app, fake, process)
  }

  #[test]
  fn legacy_group_summary_navigation_enters_full_without_inheriting_hidden_actions() {
    for native in [false, true] {
      for rows in [4, 5] {
        for code in [
          KeyCode::Up,
          KeyCode::Down,
          KeyCode::PageUp,
          KeyCode::PageDown,
          KeyCode::Home,
          KeyCode::End,
          KeyCode::Right,
        ] {
          let (mut app, fake, process) = legacy_group_summary(rows, native);
          let choices = (app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs);
          let showing = app.procs_shown.showing();
          let _ = app.handle_key(key('f'));
          let _ = press(&mut app, KeyCode::Down);
          let _ = press(&mut app, KeyCode::Right);
          let _ = press(&mut app, KeyCode::Down);
          assert_eq!(app.proc_view.selected_pid(), Some(631));
          render_buffer(&mut app, 80, process.bottom());
          let _ = app.handle_key(key('f'));
          assert!(app.proc_view.selected_application());
          for action in ['i', 'e', 'c', 'k'] {
            let _ = app.handle_key(key(action));
          }
          assert!(app.info.is_none() && !app.kill.is_open() && fake.calls().is_empty());
          // No frame after f: navigation must inspect current geometry, not old full targets.
          let _ = press(&mut app, code);
          assert!(app.panels.fullscreen, "rows={rows}, native={native}, key={code:?}");
          if code == KeyCode::Down {
            assert_eq!(app.proc_view.selected_pid(), Some(631));
          }
          assert_eq!((app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs), choices);
          assert_eq!(app.procs_shown.showing(), showing);
        }
      }
    }
  }

  #[test]
  fn legacy_group_summary_mouse_reaches_rows_headers_and_full_scroll_but_keeps_empty_raw_routes() {
    for native in [false, true] {
      for rows in [3, 4, 5] {
        let (mut app, fake, process) = legacy_group_summary(rows, native);
        let height = process.bottom();
        let showing = app.procs_shown.showing();
        let choices = (app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs);
        let disk = app.legacy_layout(Rect::new(0, 0, 80, height)).2.unwrap();
        click(&mut app, disk.x + 2, disk.y + 1);
        assert_eq!(app.panels.focus, Panel::Disk);
        click(&mut app, process.x + 12, process.y + 2);
        assert_eq!(app.panels.focus, Panel::Processes);
        assert_eq!(app.proc_view.selected_application(), rows > 3);
        assert!(app.panels_legacy());
        for action in ['i', 'e', 'c', 'k'] {
          let _ = app.handle_key(key(action));
        }
        assert!(app.info.is_none() && !app.kill.is_open() && fake.calls().is_empty());
        if rows > 3 {
          let buf = render_buffer(&mut app, 80, height);
          let header = row(&buf, process.y + 1);
          click(&mut app, x_of(&header, "MEM"), process.y + 1);
          assert_eq!(app.cfg.proc_sort, ProcSort::Mem);
          assert!(!app.panels.fullscreen);
        }
        for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
          render_buffer(&mut app, 80, height);
          app.handle_mouse(mouse(kind, process.x + 12, process.y + 1));
          assert_eq!(app.panels.fullscreen, rows > 3, "rows={rows}, native={native}");
          if rows > 3 {
            let _ = app.handle_key(key('f'));
          }
        }
        assert_eq!((app.cfg.panel_details, app.cfg.disk_details, app.cfg.show_procs), choices);
        assert_eq!(app.procs_shown.showing(), showing);
        let _ = app.handle_key(key('g'));
        render_buffer(&mut app, 80, height);
        let sort = app.cfg.proc_sort;
        click(&mut app, process.x + 12, process.y + 1);
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, process.x + 12, process.y + 1));
        let _ = press(&mut app, KeyCode::Down);
        assert!(!app.panels.fullscreen && app.panels_legacy());
        assert_eq!(app.cfg.proc_sort, sort);
      }
    }
  }

  #[test]
  fn every_compact_transition_removes_hidden_child_actions_before_another_key() {
    for transition in ['f', '6', 'd', 'R'] {
      let (mut app, fake) = info_app();
      let mut procs = varied_procs();
      for proc in &mut procs {
        proc.meta.instance = format!("instance-{}", proc.pid);
        proc.meta.known = (true, true);
        if proc.pid > 100 {
          proc.meta.app = Some(crate::proc_groups::AppIdentity {
            id: "example-app".into(),
            name: "Example App".into(),
          });
        }
      }
      app.update_metrics(Metrics {
        fans: ["fan0", "fan1"]
          .map(|name| FanMetric { name: name.into(), rpm: 1800, max_rpm: None })
          .into(),
        ..test_metrics()
      });
      app.cell_pixels = Some((9, 18));
      put_procs(&mut app, procs);
      if transition == 'f' {
        app.cfg.panel_details = [false; 6];
      }
      if transition == '6' {
        app.cfg.panel_details = [false; 6];
        app.cfg.panel_details[5] = true;
      }
      if transition == 'd' {
        app.cfg.disk_details = true;
      }
      let _ = app.handle_key(key('g'));
      let _ = app.handle_key(key('f'));
      let _ = press(&mut app, KeyCode::Down);
      let _ = press(&mut app, KeyCode::Right);
      let _ = press(&mut app, KeyCode::Down);
      assert_eq!(app.proc_view.selected_pid(), Some(631));
      render_buffer(&mut app, 120, 40);
      if transition != 'f' {
        let _ = app.handle_key(key('f'));
        render_buffer(&mut app, 120, 40);
        assert_eq!(app.proc_view.selected_pid(), Some(631));
      }
      if transition == 'R' {
        render_buffer(&mut app, 80, 24);
      } else {
        let _ = app.handle_key(key(transition));
      }
      // No draw between a density key and these actions: stale targets cannot authorize them.
      assert!(app.proc_view.selected_application(), "transition={transition}");
      assert_eq!(app.proc_view.selected_pid(), None);
      for action in ['i', 'e', 'c', 'k'] {
        let _ = app.handle_key(key(action));
      }
      assert!(app.info.is_none() && !app.kill.is_open(), "transition={transition}");
      assert!(
        fake.calls().is_empty()
          && fake.0.borrow().revealed.is_empty()
          && fake.0.borrow().copied.is_empty()
      );
      let _ = app.handle_key(key('f'));
      render_buffer(&mut app, 80, 24);
      let _ = press(&mut app, KeyCode::Down);
      assert_eq!(app.proc_view.selected_pid(), Some(631));
      let _ = app.handle_key(key('k'));
      assert!(app.kill.is_open(), "an explicitly selected visible child remains actionable");
      assert_eq!(fake.calls(), [(631, 0)]);
    }
  }

  #[test]
  fn compact_standalone_actions_require_a_visible_root_after_passive_reordering() {
    let (mut app, fake) = info_app();
    let mut own = varied_procs()[1].clone();
    own.cpu_pct = 0.0;
    own.meta.instance = "single-631".into();
    own.meta.known = (true, true);
    let mut procs = vec![own.clone()];
    for index in 0..8 {
      let mut proc = own.clone();
      proc.pid = 9000 + index;
      proc.name = format!("worker{index}");
      proc.cpu_pct = index as f32 + 1.0;
      proc.meta.instance = format!("single-{}", proc.pid);
      procs.push(proc);
    }
    put_procs(&mut app, procs.clone());
    app.cfg.panel_details = [false; 6];
    let _ = app.handle_key(key('g'));
    let _ = app.handle_key(key('f'));
    let _ = press(&mut app, KeyCode::Down);
    let _ = press(&mut app, KeyCode::End);
    assert_eq!(app.proc_view.selected_pid(), Some(631));
    let _ = app.handle_key(key('f'));
    assert_eq!(app.proc_view.selected_pid(), None, "the ninth root is hidden in compact mode");
    for action in ['i', 'e', 'c', 'k'] {
      let _ = app.handle_key(key(action));
    }
    assert!(app.info.is_none() && !app.kill.is_open() && fake.calls().is_empty());
    procs[0].cpu_pct = 100.0;
    put_procs(&mut app, procs.clone());
    render_buffer(&mut app, 80, 24);
    let area =
      app.panels.targets.iter().find(|(panel, _)| *panel == super::Panel::Processes).unwrap().1;
    click(&mut app, area.x + 10, area.y + 2);
    assert_eq!(app.proc_view.selected_pid(), Some(631));
    let _ = app.handle_key(key('k'));
    assert!(app.kill.is_open());
    let _ = app.handle_key(key('q'));
    let calls = fake.calls();
    let _ = app.handle_key(key('S'));
    assert_eq!(app.proc_view.selected_pid(), None, "a sort cannot retain actions on a hidden root");
    let _ = app.handle_key(key('S'));
    render_buffer(&mut app, 80, 24);
    click(&mut app, area.x + 10, area.y + 2);
    assert_eq!(app.proc_view.selected_pid(), Some(631));
    procs[0].cpu_pct = 0.0;
    put_procs(&mut app, procs);
    assert_eq!(app.proc_view.selected_pid(), None, "a passive sample moved it outside Top 5");
    for action in ['i', 'e', 'c', 'k'] {
      let _ = app.handle_key(key(action));
    }
    assert!(app.info.is_none() && !app.kill.is_open());
    assert_eq!(fake.calls(), calls);
    let mut promoted = own;
    promoted.cpu_pct = 100.0;
    put_procs(&mut app, vec![promoted]);
    render_buffer(&mut app, 80, 24);
    click(&mut app, area.x + 10, area.y + 2);
    assert_eq!(app.proc_view.selected_pid(), Some(631));
    render_buffer(&mut app, 80, 3);
    assert_eq!(app.proc_view.selected_pid(), None, "a one-line area cannot retain PID actions");
    for action in ['i', 'e', 'c', 'k'] {
      let _ = app.handle_key(key(action));
    }
    assert!(app.info.is_none() && !app.kill.is_open());
    assert_eq!(fake.calls(), calls);
  }

  #[test]
  fn i_opens_the_files_of_the_selected_process_over_the_list() {
    let (mut app, fake) = info_app();
    assert!(app.handle_key(key('i')).is_continue());
    complete_info_fixture(&mut app);
    let buf = render_buffer(&mut app, 200, 50);
    let title = proc_row(&buf, 0);
    assert!(title.starts_with("╭─ WindowServer 631 ───"), "{title}");
    assert!(title.ends_with("─ copy | finder ─╮"), "{title}");
    assert!(proc_row(&buf, 1).starts_with("│ 1 fds  1 files "), "{}", proc_row(&buf, 1));
    assert!(proc_row(&buf, 2).starts_with("├─ / filter ───"), "{}", proc_row(&buf, 2));
    assert!(proc_row(&buf, 3).starts_with(&format!("│ exe       {WINDOW_SERVER} ")));
    assert!(proc_row(&buf, 4).starts_with("│ cwd       / "), "{}", proc_row(&buf, 4));
    assert!(proc_row(&buf, 5).starts_with("│ file  r-  /var/log/system.log "));
    let bottom = row(&buf, buf.area.bottom() - 1);
    assert!(bottom.contains("s old") && bottom.ends_with(" refresh | ? | q back ─╯"));

    // it takes every key, the list's and the global ones (`q` closes it); Ctrl-C still quits
    for c in ['k', 'i', 'p', 's', 'v'] {
      assert!(app.handle_key(key(c)).is_continue(), "{c}");
    }
    assert!(!app.kill.is_open() && app.cfg.show_procs && app.cfg.view_type == ViewType::Graph);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(app.handle_key(ctrl_c), ControlFlow::Break(()));
    // the wheel moves its selection, not the list's; `e` reveals the selected file, `f` nothing
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, 100, PROC_Y + 5));
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, 100, PROC_Y + 5));
    assert!(app.handle_key(key('f')).is_continue() && fake.0.borrow().revealed.is_empty());
    assert!(app.handle_key(key('e')).is_continue());
    assert_eq!(fake.0.borrow().revealed, ["/var/log/system.log"]);
    assert_eq!(app.proc_view.selected_pid(), Some(631));

    // A changed executable invalidates old details; an explicit completion supplies the new ones.
    let pipe = OpenFile { fd: Some(4), kind: Kind::Pipe, text: String::new(), mode: "" };
    fake.0.borrow_mut().files.get_mut(&631).unwrap().as_mut().unwrap().push(pipe);
    let mut procs = varied_procs();
    (procs[1].name, procs[1].path) = ("zsh".into(), "/bin/zsh".into());
    put_procs(&mut app, procs);
    complete_info_fixture(&mut app);
    let buf = render_buffer(&mut app, 200, 50);
    assert!(proc_row(&buf, 0).starts_with("╭─ zsh 631 ─"), "{}", proc_row(&buf, 0));
    assert!(proc_row(&buf, 1).starts_with("│ 2 fds  1 files  1 pipes "));
    assert!(proc_row(&buf, 3).starts_with("│ exe       /bin/zsh "));
    // focus loss ends filter input, Esc then closes it and the list has its keys back
    assert!(app.handle_key(key('/')).is_continue());
    assert!(app.handle_event(Event::FocusLost, &RwLock::new(TUI_MIN_MS)).is_continue());
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    assert!(app.info.is_none());
    assert!(press(&mut app, KeyCode::Down).is_continue());
    assert_eq!(app.proc_view.selected_pid(), Some(2301));

    // Resizing retains the selected process and its open detail view.
    assert!(press(&mut app, KeyCode::Up).is_continue() && app.handle_key(key('i')).is_continue());
    render_buffer(&mut app, 60, 12);
    assert!(app.info.is_some());
  }

  #[test]
  fn the_help_opens_over_the_info_overlay_and_closes_back_to_it() {
    let (mut app, _fake) = info_app();
    assert!(app.handle_key(key('i')).is_continue());
    complete_info_fixture(&mut app);
    assert!(press(&mut app, KeyCode::Down).is_continue());
    let cwd_selected = |app: &mut App| {
      let buf = render_buffer(app, 200, 50);
      buf[(2, PROC_Y + 4)].modifier.contains(Modifier::REVERSED)
    };
    assert!(cwd_selected(&mut app));

    // over it the help takes the keys and the wheel; Esc closes the help, not the overlay, and
    // `copied` went with the `?`
    assert!(app.handle_key(key('c')).is_continue());
    assert!(row(&render_buffer(&mut app, 200, 50), 49).starts_with("╰─ copied ─"));
    assert!(app.handle_key(key('?')).is_continue());
    assert!(render_to_string(&mut app, 200, 50).contains("Info overlay"));
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, 100, PROC_Y + 5));
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    assert!(app.help.is_none() && app.info.is_some() && cwd_selected(&mut app));
    assert!(!row(&render_buffer(&mut app, 200, 50), 49).contains("copied"));

    // typed into its filter `?` is text
    assert!(app.handle_key(key('/')).is_continue() && app.handle_key(key('?')).is_continue());
    assert!(app.help.is_none());
    assert!(proc_row(&render_buffer(&mut app, 200, 50), 2).starts_with("├─ /?█ "));
  }

  #[test]
  fn q_closes_the_info_overlay_without_quitting() {
    let (mut app, _fake) = info_app();
    let row = |app: &mut App, y| proc_row(&render_buffer(app, 200, 50), y);
    assert!(app.handle_key(key('i')).is_continue());
    complete_info_fixture(&mut app);
    // typed into its filter `q` is text
    assert!(app.handle_key(key('/')).is_continue() && app.handle_key(key('q')).is_continue());
    assert!(press(&mut app, KeyCode::Enter).is_continue());
    assert!(row(&mut app, 2).starts_with("├─ /q ───"), "{}", row(&mut app, 2));
    // then it closes the overlay, with the filter set too
    assert!(app.handle_key(key('q')).is_continue());
    assert!(app.info.is_none());
    assert!(row(&mut app, 0).starts_with("╭─ proc 3 ─"), "{}", row(&mut app, 0));
    // closed: `q` quits again
    assert!(app.handle_key(key('q')).is_break());
  }

  #[test]
  fn e_shows_the_selected_process_in_finder() {
    let (mut app, fake) = info_app();
    // `f` opens the full process panel without revealing a path.
    assert!(app.handle_key(key('f')).is_continue() && fake.0.borrow().revealed.is_empty());
    assert!(app.panels.fullscreen);
    assert!(app.handle_key(key('f')).is_continue());
    assert!(!app.panels.fullscreen);
    assert!(app.handle_key(key('e')).is_continue());
    assert_eq!(fake.0.borrow().revealed, [WINDOW_SERVER]);

    // typed into the filter it is text; without a selection `i` and `e` do nothing
    assert!(app.handle_key(key('/')).is_continue() && app.handle_key(key('e')).is_continue());
    assert_eq!(app.proc_view.filter(), "e");
    for code in [KeyCode::Esc, KeyCode::Esc, KeyCode::Char('e'), KeyCode::Char('i')] {
      assert!(press(&mut app, code).is_continue());
    }
    assert_eq!((app.proc_view.selected_pid(), app.info.is_none()), (None, true));
    assert_eq!(fake.0.borrow().revealed.len(), 1);

    // nothing for a process without a readable path
    let mut app = app_with_procs(test_procs());
    let (kill, fake) = FakeSys::kill(&[]);
    app.kill = kill;
    assert!(press(&mut app, KeyCode::Down).is_continue() && app.handle_key(key('e')).is_continue());
    assert!(fake.0.borrow().revealed.is_empty());
  }

  #[test]
  fn c_copies_the_path_of_the_selected_process() {
    let (mut app, fake) = info_app();
    let bottom = |app: &mut App| row(&render_buffer(app, 200, 50), 49);
    assert!(app.handle_key(key('c')).is_continue());
    assert_eq!(fake.0.borrow().copied, [WINDOW_SERVER]);
    // `copied` faint in place of the POWER note until the next key
    let buf = render_buffer(&mut app, 200, 50);
    assert!(row(&buf, 49).starts_with("╰─ copied ─"), "{}", row(&buf, 49));
    assert_eq!(buf[(3, 49)].modifier, Modifier::DIM);
    assert!(press(&mut app, KeyCode::Down).is_continue());
    assert!(bottom(&mut app).starts_with("╰─ POWER: own processes only ─"));

    // typed into the filter it is text; nothing for a process without a readable path
    assert!(app.handle_key(key('/')).is_continue() && app.handle_key(key('c')).is_continue());
    assert_eq!((app.proc_view.filter(), fake.0.borrow().copied.len()), ("c", 1));
    let mut app = app_with_procs(test_procs());
    let (kill, fake) = FakeSys::kill(&[]);
    app.kill = kill;
    assert!(press(&mut app, KeyCode::Down).is_continue() && app.handle_key(key('c')).is_continue());
    assert!(fake.0.borrow().copied.is_empty() && !bottom(&mut app).contains("copied"));
  }

  #[test]
  fn k_typed_into_the_filter_stays_text() {
    let (mut app, fake) = kill_app();
    assert!(app.handle_key(key('/')).is_continue() && app.handle_key(key('k')).is_continue());
    assert_eq!((app.proc_view.filter(), app.kill.is_open(), fake.calls()), ("k", false, vec![]));
  }

  #[test]
  fn k_after_moving_from_the_filter_into_the_list_opens_the_popup() {
    let mut app = app_with_procs(varied_procs());
    for c in "/saf".chars() {
      assert!(app.handle_key(key(c)).is_continue());
    }
    assert!(press(&mut app, KeyCode::Down).is_continue());
    assert!(app.handle_key(key('k')).is_continue());
    assert_eq!((app.proc_view.filter(), app.kill.is_open()), ("saf", true));
  }

  #[test]
  fn a_sample_started_before_a_hide_and_show_never_reaches_the_list() {
    let mut app = test_app();
    render_buffer(&mut app, 200, 50);

    // a sampler that reports each sample as it starts and finishes it only when released
    let (started_tx, started) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();
    let gate = Arc::new(Mutex::new(gate));
    let new_sampler = move || {
      let (started_tx, gate) = (started_tx.clone(), gate.clone());
      move || {
        let _ = started_tx.send(());
        let _ = gate.lock().unwrap().recv();
        test_procs()
      }
    };
    let (tx, rx) = mpsc::channel();
    let msec = Arc::new(RwLock::new(TUI_MIN_MS));
    run_procs_thread(tx, msec.clone(), app.procs_shown.clone(), new_sampler);

    let timeout = Duration::from_secs(5);
    // Lets the next sample of the process thread run to its end.
    let finish_sample = || {
      started.recv_timeout(timeout).expect("no sample started");
      release.send(()).unwrap();
    };
    // Hands the next event of the process thread to the app.
    let take_event = |app: &mut App| {
      let event = rx.recv_timeout(timeout).expect("no process sample");
      assert!(app.handle_event(event, &msec).is_continue());
    };

    // the baseline, then a sample that runs while the panel is hidden and shown again
    finish_sample();
    started.recv_timeout(timeout).expect("no sample started");
    app.cfg.show_procs = false;
    render_buffer(&mut app, 60, 12);
    app.cfg.show_procs = true;
    render_buffer(&mut app, 200, 50);
    assert!(app.procs_visible());
    release.send(()).unwrap();
    take_event(&mut app);
    assert_eq!(app.proc_view.procs(), None, "a stale sample reached the list");
    assert!(render_to_string(&mut app, 200, 50).contains("collecting…"));

    // the new showing: its own baseline, then its first sample fills the list
    finish_sample();
    finish_sample();
    take_event(&mut app);
    assert_eq!(app.proc_view.procs(), Some(test_procs().as_slice()));
  }
}
