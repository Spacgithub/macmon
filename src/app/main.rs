//! The macmon command-line application.

use std::error::Error;
use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, RwLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use clap::parser::ValueSource;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

mod app_network;
mod battery;
mod bluetooth;
mod config;
mod fds;
mod find_clpc;
mod proc_groups;
mod process_demand;
mod procs;
mod query;
mod serve;
mod source;
mod stress;
mod tui;
mod web;

use macmon::diagnostics::print_debug;
use macmon::{Metrics, Sampler};
use serde_json::{Number, Value};
use tui::App;

// JSON output keeps the v0.7 field names as deprecated aliases.
#[derive(serde::Serialize)]
struct JsonMetrics<'a> {
  #[serde(flatten)]
  metrics: &'a Metrics,
  cpu_usage_pct: f32,
  ecpu_usage: (u32, f32),
  pcpu_usage: (u32, f32),
  gpu_usage: (u32, f32),
}

#[allow(deprecated)]
fn metrics_to_json_value(metrics: &Metrics) -> Result<Value, serde_json::Error> {
  serde_json::to_value(JsonMetrics {
    metrics,
    cpu_usage_pct: metrics.cpu_scaled_ratio,
    ecpu_usage: (metrics.ecpu_freq_mhz, metrics.ecpu_scaled_ratio),
    pcpu_usage: (metrics.pcpu_freq_mhz, metrics.pcpu_scaled_ratio),
    gpu_usage: (metrics.gpu_freq_mhz, metrics.gpu_scaled_ratio),
  })
}

/// The public text exports round floats but preserve integer counters and unavailable readings.
/// Dashboard samples and shared collector frames use full precision.
fn rounded_metrics_to_json_value(metrics: &Metrics) -> Result<Value, serde_json::Error> {
  let mut value = metrics_to_json_value(metrics)?;
  round_floats(&mut value);
  Ok(value)
}

fn round_floats(value: &mut Value) {
  match value {
    Value::Number(n) if n.is_f64() => {
      let rounded = n.as_f64().and_then(|x| Number::from_f64((x * 1e6).round() / 1e6));
      if let Some(rounded) = rounded {
        *n = rounded;
      }
    }
    Value::Array(values) => values.iter_mut().for_each(round_floats),
    Value::Object(values) => values.values_mut().for_each(round_floats),
    _ => {}
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum StressMode {
  /// Cyclic CPU load: one second busy, one second idle
  Pulse,
  /// Continuous CPU-only load
  Cpu,
  /// Continuous GPU-only load
  Gpu,
  /// Repeated OCR with its main compute stage assigned to the Neural Engine
  Ane,
  /// Continuous CPU, GPU, and ANE load
  All,
}

#[derive(Debug, Subcommand)]
enum Commands {
  #[command(name = "__collector", hide = true)]
  Collector {
    #[arg(long, default_value_t = 1000)]
    initial_ms: u32,
  },
  /// Output metrics in JSON format (suitable for piping)
  #[command(alias = "raw")]
  Pipe {
    /// Number of samples to run for. Set to 0 to run indefinitely
    #[arg(short, long, default_value_t = 0)]
    samples: u32,

    /// Include SoC information in the output
    #[arg(long, default_value_t = false)]
    soc_info: bool,
  },

  /// Serve metrics over HTTP (JSON at /json, Prometheus at /metrics)
  Serve {
    /// Host address to listen on
    #[arg(long, default_value = "0.0.0.0")]
    host: String,

    /// Port to listen on
    #[arg(short, long, default_value_t = 9090)]
    port: u16,

    /// Install as a launchd service (auto-start on login)
    #[arg(long, default_value_t = false)]
    install: bool,

    /// Uninstall the launchd service
    #[arg(long, default_value_t = false)]
    uninstall: bool,

    /// Explicitly install a user LaunchAgent (also the default for --install)
    #[arg(long, requires = "install", conflicts_with = "uninstall")]
    agent: bool,
  },

  /// Control the browser dashboard (starts and opens by default)
  #[command(
    after_help = "Without a subcommand, starts background monitoring and opens the dashboard.\nClosing the browser tab keeps monitoring active; use 'macmon web stop' to stop the backend.\nA separate terminal monitor and login startup preferences are preserved."
  )]
  Web {
    #[command(subcommand)]
    action: Option<web::Action>,
  },

  /// Print debug information
  Debug,

  /// Find CLPC power counters with CPU/GPU/ANE loads
  FindClpc {
    /// Verify against Apple powermetrics (sudo for powermetrics only)
    #[arg(long)]
    powermetrics: bool,
  },

  /// Generate load for testing metrics
  Stress {
    /// Load pattern to generate
    #[arg(value_enum, default_value = "pulse")]
    mode: StressMode,

    /// Number of CPU worker threads. Ignored in GPU and ANE modes
    #[arg(short, long)]
    workers: Option<usize>,

    /// Stop after this many seconds (after ANE warmup in ane/all). Runs until Ctrl-C when omitted
    #[arg(short, long)]
    duration: Option<u64>,

    /// Pulse all workloads: SECONDS busy, then SECONDS idle (default: 2 when enabled)
    #[arg(long, value_name = "SECONDS", num_args = 0..=1, default_missing_value = "2",
      value_parser = clap::value_parser!(u64).range(1..))]
    pulse: Option<u64>,
  },
}

/// Sudoless performance monitoring CLI tool for Apple Silicon processors
/// https://github.com/vladkens/macmon
#[derive(Debug, Parser)]
#[command(version, verbatim_doc_comment)]
struct Cli {
  #[command(subcommand)]
  command: Option<Commands>,

  /// Update interval in milliseconds
  #[arg(short, long, global = true, default_value_t = 1000)]
  interval: u32,
}

fn clock(seconds: u64) -> String {
  format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

fn run_stress(
  mode: StressMode,
  workers: Option<usize>,
  duration: Option<u64>,
  pulse: Option<u64>,
) -> Result<(), Box<dyn Error>> {
  if pulse.is_some() && mode != StressMode::All {
    return Err(
      "--pulse is supported with 'stress all'; use 'stress pulse' for the CPU-only pattern".into(),
    );
  }

  let uses_ane = matches!(mode, StressMode::Ane | StressMode::All);
  if uses_ane && duration == Some(0) {
    return Ok(());
  }

  let cpu_count = thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
  let workers = match mode {
    StressMode::Pulse => workers.unwrap_or(cpu_count.div_ceil(2)),
    StressMode::Cpu | StressMode::All => workers.unwrap_or(cpu_count),
    StressMode::Gpu | StressMode::Ane => 1,
  }
  .max(1);
  let plural = if workers == 1 { "" } else { "s" };
  let mut label = match mode {
    StressMode::Pulse => format!("CPU pulse · {workers} worker{plural}"),
    StressMode::Cpu => format!("CPU · {workers} worker{plural}"),
    StressMode::Gpu => "GPU".to_string(),
    StressMode::Ane => "ANE OCR".to_string(),
    StressMode::All => format!("CPU + GPU + ANE · {workers} CPU worker{plural}"),
  };
  if let Some(seconds) = pulse {
    label.push_str(&format!(" · {seconds}s busy / {seconds}s idle"));
  }

  let mut ane = if uses_ane { Some(stress::AneLoad::prepare()?) } else { None };
  let started = Instant::now();
  let spinner = io::stderr().is_terminal().then(|| {
    let (done, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
      let frames = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
      let mut frame = 0;

      loop {
        let elapsed = started.elapsed().as_secs();
        let timing = match duration {
          Some(total) => format!(
            "{} elapsed · {} remaining",
            clock(elapsed.min(total)),
            clock(total.saturating_sub(elapsed))
          ),
          None => format!("{} elapsed · Ctrl-C to stop", clock(elapsed)),
        };
        let mut stderr = io::stderr().lock();
        let _ = write!(stderr, "\r\x1b[2K{} {label} · {timing}", frames[frame]);
        let _ = stderr.flush();

        match receiver.recv_timeout(Duration::from_millis(100)) {
          Err(mpsc::RecvTimeoutError::Timeout) => frame = (frame + 1) % frames.len(),
          _ => break,
        }
      }
    });
    (done, handle)
  });

  let result = match mode {
    StressMode::Pulse => {
      stress::run_pattern(workers, duration);
      Ok(())
    }
    StressMode::Cpu => {
      stress::run_cpu(workers, duration);
      Ok(())
    }
    StressMode::Gpu => stress::run_gpu(duration),
    StressMode::Ane => ane.as_mut().expect("ANE workload prepared").run(duration),
    StressMode::All => {
      stress::run_all(workers, duration, pulse, ane.as_mut().expect("ANE workload prepared"))
    }
  };

  if let Some((done, handle)) = spinner {
    let _ = done.send(());
    let _ = handle.join();
    let mut stderr = io::stderr().lock();
    let _ = write!(stderr, "\r\x1b[2K");
    let _ = stderr.flush();
  }

  if let Some(ane) = ane {
    eprintln!(
      "ANE OCR · {} requests completed in {:.1}s",
      ane.completed_requests(),
      started.elapsed().as_secs_f64()
    );
  }

  result
}

/// The first tick of the nonzero interval after the last scheduled tick and after `now`.
/// Skip overrun ticks without drifting from the original schedule.
fn next_tick(sampled_at: Instant, interval: Duration, now: Instant) -> Instant {
  let mut tick = sampled_at + interval;
  while tick <= now {
    tick += interval;
  }
  tick
}

// LaunchAgents keep the six arguments recognized by the desktop dashboard controller.
const SERVE_INTERVAL_ENV: &str = "MACMON_SERVE_INTERVAL_MS";

fn serve_interval(explicit: Option<u32>, installed: Option<&str>) -> Option<u32> {
  explicit.or_else(|| installed.and_then(|value| value.parse().ok())).map(|ms| ms.max(100))
}

fn main() -> Result<(), Box<dyn Error>> {
  let args = Cli::parse();
  let explicit_interval =
    Cli::command().get_matches().value_source("interval") == Some(ValueSource::CommandLine);

  match &args.command {
    Some(Commands::Collector { initial_ms }) => source::run(*initial_ms)?,
    Some(Commands::Pipe { samples, soc_info }) => {
      // Debug override: require CLPC CPU/GPU/ANE counters without fallback.
      let force_clpc = std::env::var("MACMON_FORCE_CLPC").is_ok_and(|x| x == "1");
      let mut sampler = if force_clpc { Sampler::with_clpc()? } else { Sampler::new()? };
      let interval = Duration::from_millis(args.interval.max(100).into());
      let mut scheduled = Instant::now();
      let mut counter = 0u32;

      let soc_info_val = if *soc_info { Some(sampler.get_soc_info().clone()) } else { None };

      loop {
        let now = Instant::now();
        scheduled = next_tick(scheduled, interval, now);
        thread::sleep(scheduled - now);
        let doc = sampler.get_metrics_now()?;

        let mut doc = rounded_metrics_to_json_value(&doc)?;
        if let Some(ref soc) = soc_info_val {
          doc["soc"] = serde_json::to_value(soc)?;
        }
        doc["timestamp"] = serde_json::to_value(chrono::Utc::now().to_rfc3339())?;
        let doc = serde_json::to_string(&doc)?;

        println!("{}", doc);

        counter += 1;
        if *samples > 0 && counter >= *samples {
          break;
        }
      }
    }
    Some(Commands::Serve { host, port, install, uninstall, agent }) => {
      let explicit = explicit_interval.then_some(args.interval);
      if *install || *agent || *uninstall {
        serve::launchd(host, *port, *install || *agent, serve_interval(explicit, None))?;
        return Ok(());
      }
      // Bind first: an occupied HTTP port must not leave a hidden sampling owner behind.
      let listener = std::net::TcpListener::bind((host.as_str(), *port))?;
      let installed = std::env::var(SERVE_INTERVAL_ENV).ok();
      let client =
        Arc::new(source::Client::connect_server(serve_interval(explicit, installed.as_deref()))?);
      let first = client
        .wait_after(None, Duration::from_secs(10))?
        .ok_or("sampling source did not become ready")?;
      let soc = Arc::new(first.soc.clone());
      let shared: serve::SharedMetrics = Arc::new(RwLock::new(Some(first)));
      let cadence = Arc::new(RwLock::new(serve::Cadence::with_source(Arc::clone(&client))));
      let shared_frames = Arc::clone(&shared);
      let process_cadence = Arc::clone(&cadence);
      thread::spawn(move || {
        let mut previous = None::<(String, u64)>;
        loop {
          let key = previous.as_ref().map(|(session, sequence)| (session.as_str(), *sequence));
          let (wait, generation) = {
            let mut control = process_cadence.write().unwrap();
            (control.refresh_process_demand(Instant::now()), control.monitoring().generation)
          };
          match client.wait_after(key, wait) {
            Ok(Some(frame)) => {
              let key = (frame.session.clone(), frame.revision);
              if process_cadence.read().unwrap().forward(&shared_frames, frame, generation) {
                previous = Some(key);
              }
            }
            Ok(None) => {}
            Err(error) => {
              eprintln!("sampling source error: {error}");
              thread::sleep(Duration::from_secs(1));
            }
          }
        }
      });
      serve::run(listener, shared, soc, cadence)?;
    }
    Some(Commands::Web { action }) => web::run(*action)?,
    Some(Commands::Debug) => print_debug()?,
    Some(Commands::FindClpc { powermetrics }) => find_clpc::run(*powermetrics)?,
    Some(Commands::Stress { mode, workers, duration, pulse }) => {
      run_stress(*mode, *workers, *duration, *pulse)?;
    }
    _ => {
      let mut app = App::new()?;

      let matches = Cli::command().get_matches();
      let msec = match matches.value_source("interval") {
        Some(ValueSource::CommandLine) => Some(args.interval),
        _ => None,
      };

      app.run_loop(msec)?;
    }
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn public_json_rounds_floats_without_changing_integer_counters_or_aliases() {
    let metrics = Metrics {
      cpu_scaled_ratio: 0.8613838,
      gpu_scaled_ratio: 0.000123456,
      gpu_freq_mhz: 123,
      network: Some(vec![macmon::NetworkMetric {
        rx_bytes: u64::MAX,
        rx_bytes_per_sec: Some(0.123456789),
        ..Default::default()
      }]),
      ..Default::default()
    };
    let raw = metrics_to_json_value(&metrics).unwrap();
    let value = rounded_metrics_to_json_value(&metrics).unwrap();
    assert_eq!(value["cpu_scaled_ratio"], 0.861384);
    assert_eq!(value["cpu_usage_pct"], value["cpu_scaled_ratio"]);
    assert_eq!(value["gpu_usage"], serde_json::json!([123, 0.000123]));
    assert_eq!(value["network"][0]["rx_bytes"].as_u64(), Some(u64::MAX));
    assert_eq!(value["network"][0]["rx_bytes_per_sec"], 0.123457);
    assert!(value["network"][0]["tx_bytes_per_sec"].is_null());
    assert_ne!(raw["cpu_scaled_ratio"], value["cpu_scaled_ratio"]);
    assert_eq!(raw["network"][0]["rx_bytes_per_sec"], 0.123456789);
  }

  #[test]
  fn service_interval_prefers_the_cli_and_leaves_default_cadence_to_the_owner() {
    assert_eq!(serve_interval(None, None), None);
    assert_eq!(serve_interval(None, Some("5000")), Some(5000));
    assert_eq!(serve_interval(Some(1000), Some("5000")), Some(1000));
    assert_eq!(serve_interval(Some(0), None), Some(100));
    assert_eq!(serve_interval(None, Some("unknown")), None);
  }

  #[test]
  fn web_defaults_to_open_and_parses_explicit_controls() {
    for (args, expected) in [
      (vec!["macmon", "web"], None),
      (vec!["macmon", "web", "start"], Some(web::Action::Start)),
      (vec!["macmon", "web", "stop"], Some(web::Action::Stop)),
      (vec!["macmon", "web", "status"], Some(web::Action::Status)),
    ] {
      let cli = Cli::try_parse_from(args).unwrap();
      let Some(Commands::Web { action }) = cli.command else { panic!("expected web") };
      assert_eq!(action, expected);
    }
    assert!(Cli::try_parse_from(["macmon", "web", "unknown"]).is_err());
    assert!(Cli::try_parse_from(["macmon"]).unwrap().command.is_none());
  }

  #[test]
  fn web_controls_and_default_behavior_are_discoverable_in_help() {
    for flag in ["-h", "--help"] {
      for (args, expected) in [
        (vec!["macmon", flag], vec!["web"]),
        (
          vec!["macmon", "web", flag],
          vec!["start", "stop", "status", "opens the dashboard", "stop the backend"],
        ),
        (vec!["macmon", "web", "start", flag], vec!["without opening the browser"]),
        (vec!["macmon", "web", "stop", flag], vec!["release its port"]),
        (vec!["macmon", "web", "status", flag], vec!["service state"]),
      ] {
        let help = Cli::try_parse_from(args).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        for text in expected {
          assert!(help.to_string().contains(text), "missing {text} in {help}");
        }
      }
    }
  }

  #[test]
  fn serve_keeps_its_default_listener_and_explicit_loopback_option() {
    for (args, expected) in [
      (vec!["macmon", "serve"], "0.0.0.0"),
      (vec!["macmon", "serve", "--host", "127.0.0.1"], "127.0.0.1"),
    ] {
      let cli = Cli::try_parse_from(args).unwrap();
      let Some(Commands::Serve { host, port, .. }) = cli.command else {
        panic!("expected serve");
      };
      assert_eq!(host, expected);
      assert_eq!(port, 9090);
    }
  }

  #[test]
  fn explicit_agent_uses_the_existing_login_install_path() {
    let cli = Cli::try_parse_from(["macmon", "serve", "--install", "--agent"]).unwrap();
    assert!(matches!(cli.command, Some(Commands::Serve { install: true, agent: true, .. })));
    assert!(Cli::try_parse_from(["macmon", "serve", "--agent"]).is_err());
    assert!(Cli::try_parse_from(["macmon", "serve", "--uninstall", "--agent"]).is_err());
  }

  #[test]
  fn scheduled_sampling_skips_overruns_and_stays_anchored() {
    let origin = Instant::now();
    let interval = Duration::from_millis(100);
    for (elapsed, expected) in [(0, 100), (80, 100), (100, 200), (395, 400)] {
      assert_eq!(
        next_tick(origin, interval, origin + Duration::from_millis(elapsed)),
        origin + Duration::from_millis(expected)
      );
    }
  }

  #[test]
  fn zero_duration_ane_and_all_skip_warmup() {
    for mode in [StressMode::Ane, StressMode::All] {
      run_stress(mode, None, Some(0), None).unwrap();
    }
  }

  #[test]
  fn parses_optional_pulse_interval_for_all() {
    for (args, expected) in [
      (vec!["macmon", "stress", "all"], None),
      (vec!["macmon", "stress", "all", "--pulse"], Some(2)),
      (vec!["macmon", "stress", "all", "--pulse", "3"], Some(3)),
      (vec!["macmon", "stress", "all", "--pulse", "--duration", "10"], Some(2)),
    ] {
      let cli = Cli::try_parse_from(args).unwrap();
      let Some(Commands::Stress { mode: StressMode::All, pulse, .. }) = cli.command else {
        panic!("expected stress all");
      };
      assert_eq!(pulse, expected);
    }
    for value in ["0", "-1", "nope"] {
      assert!(Cli::try_parse_from(["macmon", "stress", "all", "--pulse", value]).is_err());
    }
  }

  #[test]
  fn pulse_requires_all_and_zero_duration_skips_load() {
    assert!(run_stress(StressMode::Cpu, None, Some(0), Some(2)).is_err());
    run_stress(StressMode::All, None, Some(0), Some(2)).unwrap();
  }
}
