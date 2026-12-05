//! Per-process resource usage (CPU, memory, energy).
//!
//! libproc reads the current user's processes. Other users' processes come from `/bin/ps`, which
//! has CPU time and RSS but no energy counter. GPU time of every process comes from the GPU's user
//! clients in the IORegistry.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem;
use std::process::{Command, Stdio};
use std::time::Instant;

use core_foundation::array::CFArray;
use core_foundation::base::{CFAllocatorRef, CFType, CFTypeRef, TCFType, kCFAllocatorDefault};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};

use crate::proc_groups::{self, Identity, Ownership, ProcGroup, ProcMeta};

const RUSAGE_INFO_V4: c_int = 4;
const RUSAGE_INFO_V6: c_int = 6;

/// `ps` output columns; `comm` goes last as it may contain spaces.
const PS_COLUMNS: &str = "pid=,uid=,rss=,time=,comm=";
/// `ps` prints CPU time in 10 ms steps, 1 % of a one-second interval: CPU % of `ps` rows is
/// averaged over this many intervals, so idle processes don't jump between 0 % and 1 %.
const PS_CPU_INTERVALS: usize = 3;

/// `struct rusage_info_v6` from the macOS SDK `sys/resource.h`. `rusage_info_v4` is a prefix of
/// it, so the same buffer serves both flavors.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
#[allow(dead_code)] // FFI layout, most fields are unused
struct rusage_info_v6 {
  ri_uuid: [u8; 16],
  ri_user_time: u64,
  ri_system_time: u64,
  ri_pkg_idle_wkups: u64,
  ri_interrupt_wkups: u64,
  ri_pageins: u64,
  ri_wired_size: u64,
  ri_resident_size: u64,
  ri_phys_footprint: u64,
  ri_proc_start_abstime: u64,
  ri_proc_exit_abstime: u64,
  ri_child_user_time: u64,
  ri_child_system_time: u64,
  ri_child_pkg_idle_wkups: u64,
  ri_child_interrupt_wkups: u64,
  ri_child_pageins: u64,
  ri_child_elapsed_abstime: u64,
  ri_diskio_bytesread: u64,
  ri_diskio_byteswritten: u64,
  ri_cpu_time_qos_default: u64,
  ri_cpu_time_qos_maintenance: u64,
  ri_cpu_time_qos_background: u64,
  ri_cpu_time_qos_utility: u64,
  ri_cpu_time_qos_legacy: u64,
  ri_cpu_time_qos_user_initiated: u64,
  ri_cpu_time_qos_user_interactive: u64,
  ri_billed_system_time: u64,
  ri_serviced_system_time: u64,
  ri_logical_writes: u64,
  ri_lifetime_max_phys_footprint: u64,
  ri_instructions: u64,
  ri_cycles: u64,
  ri_billed_energy: u64,
  ri_serviced_energy: u64,
  ri_interval_max_phys_footprint: u64,
  ri_runnable_time: u64,
  ri_flags: u64,
  ri_user_ptime: u64,
  ri_system_ptime: u64,
  ri_pinstructions: u64,
  ri_pcycles: u64,
  ri_energy_nj: u64,
  ri_penergy_nj: u64,
  ri_secure_time_in_system: u64,
  ri_secure_ptime_in_system: u64,
  ri_neural_footprint: u64,
  ri_lifetime_max_neural_footprint: u64,
  ri_interval_max_neural_footprint: u64,
  ri_conclave_footprint: u64,
  ri_page_wait_time_mach: u64,
  ri_page_cache_hits: u64,
  ri_reserved: [u64; 6],
}

#[repr(C)]
#[derive(Default)]
struct MachTimebaseInfo {
  numer: u32,
  denom: u32,
}

unsafe extern "C" {
  fn mach_timebase_info(info: *mut MachTimebaseInfo) -> c_int;
}

#[link(name = "IOKit", kind = "framework")]
#[rustfmt::skip]
unsafe extern "C" {
  fn IOServiceMatching(name: *const c_char) -> CFDictionaryRef;
  fn IOServiceGetMatchingServices(main_port: u32, matching: CFDictionaryRef, existing: *mut u32) -> c_int;
  fn IORegistryEntryGetChildIterator(entry: u32, plane: *const c_char, iterator: *mut u32) -> c_int;
  fn IORegistryEntryGetRegistryEntryID(entry: u32, id: *mut u64) -> c_int;
  fn IORegistryEntryCreateCFProperty(entry: u32, key: CFStringRef, allocator: CFAllocatorRef, options: u32) -> CFTypeRef;
  fn IOIteratorNext(iterator: u32) -> u32;
  fn IOIteratorIsValid(iterator: u32) -> c_int;
  fn IOObjectRelease(object: u32) -> u32;
}

/// One row of the process list.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProcInfo {
  pub pid: i32,
  pub name: String,
  /// Executable path; empty when it isn't readable.
  pub path: String,
  pub user: String,
  /// 100% = one fully busy core, as in Activity Monitor.
  pub cpu_pct: f32,
  /// User + system CPU time since the process started; in 10 ms steps for other users' processes.
  pub cpu_time_ns: u64,
  /// Physical footprint (Activity Monitor's "Memory") of the current user's processes. Other
  /// users' processes come from `ps`, which has only the resident size: it counts shared pages and
  /// leaves out compressed memory, so the two compare only roughly.
  pub mem_bytes: u64,
  /// `None` when the energy counter isn't readable: other users' processes, and every process
  /// before macOS 13 (no `rusage_info_v6`).
  pub power_w: Option<f32>,
  /// Share of the interval the GPU spent on the process, 0..=100.
  pub gpu_pct: f32,
  /// Start time in seconds and microseconds, tells the process from a later one with the same
  /// pid; `None` for other users' processes (`ps` has no exact start time).
  pub started: Option<(u64, u64)>,
  pub meta: ProcMeta,
}

/// Minimal dashboard rows; unavailable interval rates remain distinct from measured idle.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct DashboardProc {
  pid: i32,
  name: String,
  cpu_pct: Option<f32>,
  gpu_pct: Option<f32>,
  mem_bytes: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct ProcessSnapshot {
  pub rows: Vec<DashboardProc>,
  pub groups: Vec<ProcGroup>,
  #[serde(with = "crate::source::instant")]
  pub sampled: Instant,
}

/// Cumulative counters of one process; rates come from two snapshots.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Counters {
  /// Process start time, tells a reused pid apart.
  start: u64,
  /// User + system CPU time.
  cpu_ns: u64,
  /// Lifetime energy, None when unavailable.
  energy_nj: Option<u64>,
}

/// Process state read from libproc or `ps`, before rates are computed.
#[derive(Debug, Clone, PartialEq)]
struct Raw {
  pid: i32,
  identity: Option<Identity>,
  coalition: Option<proc_groups::Coalition>,
  uid: u32,
  mem_bytes: u64,
  counters: Counters,
  gpu_delta: GpuDelta,
  /// Changes on exec; with the start time tells a reused pid apart. libproc cuts it to 15 bytes,
  /// so an exec between executables named alike keeps it, as it keeps the start time.
  comm: String,
  /// Executable path, `None` when it isn't readable; changes on exec, also where `comm` doesn't.
  path: Option<String>,
  /// Name shown when the executable path isn't readable.
  fallback: String,
  /// Read from `ps`: CPU time in 10 ms steps.
  ps: bool,
  /// Start time in seconds and microseconds of `proc_bsdinfo`; `None` from `ps`.
  started: Option<(u64, u64)>,
}

fn finish_identity(raw: &mut Raw, before: Option<Identity>, after: Option<Identity>) -> bool {
  match proc_groups::consistent(before, after) {
    Ok(identity) => {
      raw.identity = identity;
      true
    }
    Err(()) => false,
  }
}

// MARK: Rates

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Usage {
  cpu_pct: f32,
  power_w: Option<f32>,
}

/// Rates between two snapshots taken `elapsed_ns` apart. A first sample, a reused pid (different
/// start time) or a counter going backwards reads as idle instead of a spike.
fn usage(prev: Option<&Counters>, cur: &Counters, elapsed_ns: u64) -> Usage {
  let idle = Usage { cpu_pct: 0.0, power_w: cur.energy_nj.map(|_| 0.0) };
  let Some(prev) = prev else { return idle };
  if elapsed_ns == 0 || prev.start != cur.start || cur.cpu_ns < prev.cpu_ns {
    return idle;
  }

  let energy_nj = match (prev.energy_nj, cur.energy_nj) {
    (Some(prev), Some(cur)) if cur < prev => return idle,
    (Some(prev), Some(cur)) => Some(cur - prev),
    (None, Some(_)) => Some(0),
    (_, None) => None,
  };

  let elapsed_ns = elapsed_ns as f64;
  Usage {
    cpu_pct: ((cur.cpu_ns - prev.cpu_ns) as f64 / elapsed_ns * 100.0) as f32,
    power_w: energy_nj.map(|nj| (nj as f64 / elapsed_ns) as f32), // nJ per ns = W
  }
}

// MARK: libproc

/// Converts mach absolute time units to nanoseconds.
fn ticks_to_ns(ticks: u64, numer: u32, denom: u32) -> u64 {
  (ticks as u128 * numer as u128 / denom.max(1) as u128) as u64
}

/// String from a fixed-size C buffer that may lack the trailing NUL.
pub(crate) fn c_chars_to_string(chars: &[c_char]) -> String {
  let bytes: Vec<u8> = chars.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
  String::from_utf8_lossy(&bytes).into_owned()
}

fn basename(path: &str) -> Option<&str> {
  path.rsplit('/').next().filter(|name| !name.is_empty())
}

/// Returns whether the native enumeration is complete; a full buffer may omit new PIDs.
pub(crate) fn list_pids(pids: &mut Vec<i32>) -> bool {
  pids.clear();
  // With a NULL buffer it returns the number of pids; reserve extra for processes spawned between
  // the two calls.
  let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
  if count <= 0 {
    return false;
  }

  pids.resize(count as usize + 64, 0);
  let size = (pids.len() * mem::size_of::<i32>()) as c_int;
  let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr() as *mut c_void, size) };
  finish_pids(pids, count)
}

fn finish_pids(pids: &mut Vec<i32>, count: c_int) -> bool {
  let complete = count > 0 && (count as usize) < pids.len();
  pids.truncate(count.max(0) as usize);
  complete
}

/// `PROC_PIDTBSDINFO` of `pid`; `None` for other users' processes and gone ones.
pub(crate) fn bsd_info(pid: i32) -> Option<libc::proc_bsdinfo> {
  let mut info: libc::proc_bsdinfo = unsafe { mem::zeroed() };
  let size = mem::size_of::<libc::proc_bsdinfo>() as c_int;
  let ptr = &mut info as *mut libc::proc_bsdinfo as *mut c_void;
  let read = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, ptr, size) };
  (read == size).then_some(info)
}

fn rusage(pid: i32, flavor: c_int) -> Option<rusage_info_v6> {
  let mut info = rusage_info_v6::default();
  let ptr = &mut info as *mut rusage_info_v6 as *mut libc::rusage_info_t;
  let ret = unsafe { libc::proc_pid_rusage(pid, flavor, ptr) };
  (ret == 0).then_some(info)
}

/// Executable path; readable for processes of any user.
pub(crate) fn exe_path(pid: i32) -> Option<String> {
  let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
  let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
  if len <= 0 {
    return None;
  }

  Some(String::from_utf8_lossy(&buf[..len as usize]).into_owned())
}

/// Local detail only: returns arguments without environment strings or terminal control characters.
pub(crate) fn cmd_line(pid: i32) -> Option<String> {
  let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
  let mut read = |buf: *mut u8, size: &mut usize| unsafe {
    libc::sysctl(mib.as_mut_ptr(), 3, buf.cast(), size, std::ptr::null_mut(), 0) == 0
  };
  let mut size = 0;
  if !read(std::ptr::null_mut(), &mut size) || !(4..=1024 * 1024).contains(&size) {
    return None;
  }
  let mut buf = vec![0; size];
  read(buf.as_mut_ptr(), &mut size).then_some(())?;
  let args = parse_args(buf.get(..size)?)?;
  let mut escaped = String::with_capacity(args.len());
  for c in args.chars() {
    if c.is_control() {
      escaped.extend(c.escape_default());
    } else {
      escaped.push(c);
    }
  }
  Some(escaped)
}

/// XNU's `exec_extract_strings` aligns the path to the new process's pointer size (8 on Apple
/// Silicon) before `argc` NUL-terminated arguments.
/// `argv[0]` can be empty; skipping all zeroes would admit a subsequent environment value.
fn parse_args(buf: &[u8]) -> Option<String> {
  let (argc, rest) = buf.split_first_chunk()?;
  let argc = usize::try_from(i32::from_ne_bytes(*argc)).ok()?;
  let path = rest.iter().position(|&byte| byte == 0)?;
  let start = (path + 1).next_multiple_of(8);
  rest.get(path..start)?.iter().all(|&byte| byte == 0).then_some(())?;
  let mut words = rest[start..].split_inclusive(|&byte| byte == 0);
  let mut result = String::new();
  for index in 0..argc {
    let word = words.next()?.strip_suffix(&[0])?;
    if index > 0 {
      result.push(' ');
    }
    result.push_str(&String::from_utf8_lossy(word));
  }
  Some(result)
}

/// Reads a process through libproc; fails for other users' processes.
fn read_libproc(pid: i32, flavor: c_int, (numer, denom): (u32, u32)) -> Option<Raw> {
  let info = bsd_info(pid)?;
  let ru = rusage(pid, flavor)?;
  let comm = c_chars_to_string(&info.pbi_comm);
  let name = c_chars_to_string(&info.pbi_name);

  Some(Raw {
    pid,
    identity: None,
    coalition: None,
    uid: info.pbi_uid,
    mem_bytes: ru.ri_phys_footprint,
    counters: Counters {
      start: ru.ri_proc_start_abstime,
      cpu_ns: ticks_to_ns(ru.ri_user_time + ru.ri_system_time, numer, denom),
      energy_nj: (flavor == RUSAGE_INFO_V6).then_some(ru.ri_energy_nj),
    },
    gpu_delta: GpuDelta::default(),
    fallback: if name.is_empty() { comm.clone() } else { name },
    comm,
    path: None,
    ps: false,
    started: Some((info.pbi_start_tvsec, info.pbi_start_tvusec)),
  })
}

// MARK: ps

/// Number made of ASCII digits only (`str::parse` also accepts a leading `+`).
fn digits(s: &str) -> Option<u64> {
  if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
    return None;
  }
  s.parse().ok()
}

/// CPU time from macOS `ps -o time` in nanoseconds: `mm:ss.ss`, the minutes growing past 59.
fn parse_ps_time(s: &str) -> Option<u64> {
  let (mins, secs) = s.split_once(':')?;
  let (secs, frac_ns) = match secs.split_once('.') {
    Some((secs, frac)) if frac.len() <= 9 => {
      (secs, digits(frac)? * 10u64.pow(9 - frac.len() as u32))
    }
    Some(_) => return None,
    None => (secs, 0),
  };

  let (mins, secs) = (digits(mins)?, digits(secs)?);
  if secs >= 60 {
    return None;
  }

  let total = mins.checked_mul(60)?.checked_add(secs)?;
  total.checked_mul(1_000_000_000)?.checked_add(frac_ns)
}

/// A uid as `ps` prints it: signed, so `nobody` (4294967294) reads `-2`.
fn parse_uid(s: &str) -> Option<u32> {
  s.parse::<i32>().map(|uid| uid as u32).or_else(|_| s.parse()).ok()
}

/// One line of `ps -o pid=,uid=,rss=,time=,comm=`; the command is the rest of the line.
fn parse_ps_line(line: &str) -> Option<Raw> {
  let mut rest = line.trim();
  let mut field = || {
    let (field, tail) = rest.split_once(char::is_whitespace)?;
    rest = tail.trim_start();
    Some(field)
  };

  let pid = field()?.parse().ok()?;
  let uid = parse_uid(field()?)?;
  let rss_kib = digits(field()?)?;
  let cpu_ns = parse_ps_time(field()?)?;
  let comm = rest.to_string();

  Some(Raw {
    pid,
    identity: None,
    coalition: None,
    uid,
    mem_bytes: rss_kib.saturating_mul(1024),
    // ps has no start time, a reused pid is told apart by its command.
    counters: Counters { start: 0, cpu_ns, energy_nj: None },
    gpu_delta: GpuDelta::default(),
    fallback: basename(&comm).unwrap_or(&comm).to_string(),
    comm,
    path: None,
    ps: true,
    started: None,
  })
}

fn parse_ps(out: &str) -> Vec<Raw> {
  out.lines().filter_map(parse_ps_line).collect()
}

/// Real user id of a process; readable for processes of any user.
pub(crate) fn real_uid(pid: i32) -> Option<u32> {
  let mut info: libc::proc_bsdshortinfo = unsafe { mem::zeroed() };
  let size = mem::size_of::<libc::proc_bsdshortinfo>() as c_int;
  let ptr = &mut info as *mut libc::proc_bsdshortinfo as *mut c_void;
  let read = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDT_SHORTBSDINFO, 0, ptr, size) };
  (read == size).then_some(info.pbsi_ruid)
}

/// `ps` options selecting the processes `(pid, real uid)` libproc can't read. Most go by the name
/// of their real user (`-U`): `ps` then reads only the processes of these users, for a third of
/// the CPU of `ps -A`. The rest go by pid (`-p`, which costs more per process): those of the real
/// user `own` (the setuid `login` of each terminal tab), whose other processes libproc reads, and
/// those of a user without a name (`name` gives the uid then), as `-U` takes only known users.
fn ps_selection(
  procs: &[(i32, u32)],
  own: u32,
  mut name: impl FnMut(u32) -> String,
) -> Vec<String> {
  let (mut users, mut pids) = (BTreeSet::new(), Vec::new());
  for &(pid, ruid) in procs {
    let user = name(ruid);
    if ruid == own || user.bytes().all(|b| b.is_ascii_digit()) || user.contains(',') {
      pids.push(pid.to_string());
    } else {
      users.insert(user);
    }
  }

  let mut select = Vec::new();
  if !users.is_empty() {
    select.extend(["-U".to_string(), Vec::from_iter(users).join(",")]);
  }
  if !pids.is_empty() {
    select.extend(["-p".to_string(), pids.join(",")]);
  }
  select
}

/// Processes `select`ed from `/bin/ps`, without the `ps` process itself.
fn run_ps(select: &[String]) -> Vec<Raw> {
  ps_rows(Command::new("/bin/ps").args(select).args(["-o", PS_COLUMNS]))
}

/// Rows `cmd` prints in the `ps` format, without its own process; none when it can't run.
fn ps_rows(cmd: &mut Command) -> Vec<Raw> {
  let child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
  let Ok(child) = child else { return Vec::new() };

  let ps_pid = child.id() as i32;
  let Ok(out) = child.wait_with_output() else { return Vec::new() };
  let mut rows = parse_ps(&String::from_utf8_lossy(&out.stdout));
  rows.retain(|raw| raw.pid != ps_pid);
  rows
}

/// Adds `ps` rows for processes libproc couldn't read; libproc rows win as they carry more data.
fn merge(mut rows: Vec<Raw>, ps: Vec<Raw>) -> Vec<Raw> {
  let seen: HashSet<i32> = rows.iter().map(|raw| raw.pid).collect();
  rows.extend(ps.into_iter().filter(|raw| !seen.contains(&raw.pid)));
  rows
}

// MARK: Users

/// User name of a uid, or the uid itself when it has no passwd entry.
fn user_name(uid: u32) -> String {
  user_name_with(uid, 1024)
}

/// `user_name` starting with a `buf_len` byte buffer, grown as `getpwuid_r` asks for it.
fn user_name_with(uid: u32, buf_len: usize) -> String {
  let mut buf: Vec<c_char> = vec![0; buf_len.max(1)];
  loop {
    let mut pwd: libc::passwd = unsafe { mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let ret = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut found) };
    if ret == libc::ERANGE && buf.len() < 1 << 20 {
      buf.resize(buf.len() * 2, 0);
      continue;
    }

    if ret == 0 && !found.is_null() && !pwd.pw_name.is_null() {
      let name = unsafe { CStr::from_ptr(pwd.pw_name) }.to_string_lossy();
      if !name.is_empty() {
        return name.into_owned();
      }
    }
    return uid.to_string();
  }
}

// MARK: GPU

/// IOKit object handle, released on drop.
struct IoObject(u32);

impl Drop for IoObject {
  fn drop(&mut self) {
    if self.0 != 0 {
      unsafe { IOObjectRelease(self.0) };
    }
  }
}

impl IoObject {
  /// Copy of a registry entry property, None when it's missing.
  fn property(&self, key: &CFString) -> Option<CFType> {
    let key = key.as_concrete_TypeRef();
    let value = unsafe { IORegistryEntryCreateCFProperty(self.0, key, kCFAllocatorDefault, 0) };
    (!value.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(value) })
  }

  fn id(&self) -> Option<u64> {
    let mut id = 0;
    (unsafe { IORegistryEntryGetRegistryEntryID(self.0, &mut id) } == 0 && id != 0).then_some(id)
  }
}

/// IOKit iterator yielding owned objects.
struct IoIter(IoObject);

impl IoIter {
  /// False when the registry changed during iteration and objects may have been skipped.
  fn is_valid(&self) -> bool {
    unsafe { IOIteratorIsValid(self.0.0) != 0 }
  }
}

impl Iterator for IoIter {
  type Item = IoObject;

  fn next(&mut self) -> Option<IoObject> {
    let next = unsafe { IOIteratorNext(self.0.0) };
    (next != 0).then_some(IoObject(next))
  }
}

/// Services of an IOKit class, its subclasses included.
fn matching_services(class: &CStr) -> Option<IoIter> {
  let matching = unsafe { IOServiceMatching(class.as_ptr()) };
  if matching.is_null() {
    return None;
  }

  let mut iter = 0;
  // Takes ownership of `matching`.
  let ret = unsafe { IOServiceGetMatchingServices(0, matching, &mut iter) };
  (ret == 0).then_some(IoIter(IoObject(iter)))
}

/// Children of a registry entry in the service plane.
fn children(entry: &IoObject) -> Option<IoIter> {
  let mut iter = 0;
  let ret = unsafe { IORegistryEntryGetChildIterator(entry.0, c"IOService".as_ptr(), &mut iter) };
  (ret == 0).then_some(IoIter(IoObject(iter)))
}

/// Pid from a user client's `IOUserClientCreator`: `"pid 631, WindowServer"`.
fn parse_creator(creator: &str) -> Option<i32> {
  let rest = creator.strip_prefix("pid ")?;
  let pid = rest.split_once(',').map_or(rest, |(pid, _)| pid);
  digits(pid).and_then(|pid| i32::try_from(pid).ok())
}

/// Total `accumulatedGPUTime` (ns) of a client's `AppUsage`, an array with one dict per command
/// queue. A malformed entry means the client's total is unavailable.
fn app_usage_ns(usage: &CFType) -> Option<u64> {
  let entries = usage.downcast::<CFArray>()?;
  let key = CFString::from_static_string("accumulatedGPUTime");

  let entry_ns = |entry: *const c_void| {
    let entry = (!entry.is_null()).then(|| unsafe { CFType::wrap_under_get_rule(entry) })?;
    let entry = entry.downcast_into::<CFDictionary>()?;
    let value = *entry.find(key.as_CFTypeRef())?;
    let value = (!value.is_null()).then(|| unsafe { CFType::wrap_under_get_rule(value) })?;
    u64::try_from(value.downcast_into::<CFNumber>()?.to_i64()?).ok()
  };
  entries.iter().try_fold(0u64, |total, entry| total.checked_add(entry_ns(*entry)?))
}

struct GpuClient {
  pid: i32,
  id: Option<u64>,
  time_ns: Option<u64>,
}

/// Measured time from readable clients, plus whether it covers every current client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct GpuDelta {
  ns: u64,
  complete: bool,
}

impl GpuDelta {
  const EMPTY: Self = Self { ns: 0, complete: true };

  fn record(&mut self, gain: Option<u64>) {
    if let Some(total) = gain.and_then(|ns| self.ns.checked_add(ns)) {
      self.ns = total;
    } else {
      self.complete = false;
    }
  }
}

/// The registry identity and GPU time of each GPU user client. The clients are unregistered
/// children of the `IOAccelerator` services, so they're only found by walking the service plane.
fn read_gpu_clients() -> Option<Vec<GpuClient>> {
  let creator_key = CFString::from_static_string("IOUserClientCreator");
  let usage_key = CFString::from_static_string("AppUsage");
  let mut clients = Vec::new();

  let mut accelerators = matching_services(c"IOAccelerator")?;
  for gpu in accelerators.by_ref() {
    // Clients come and go; a registry change mid-walk invalidates the iterator, so walk again.
    walk_until_consistent(&mut clients, 3, |clients| {
      let mut iter = children(&gpu)?;
      for client in iter.by_ref() {
        let id = client.id();
        let creator = client.property(&creator_key).and_then(|v| v.downcast_into::<CFString>());
        let Some(pid) = creator.and_then(|creator| parse_creator(&creator.to_string())) else {
          // A temporarily unreadable creator doesn't prove that a previously owned client closed.
          clients.push(GpuClient { pid: 0, id, time_ns: None });
          continue;
        };
        let time_ns = client.property(&usage_key).and_then(|usage| app_usage_ns(&usage));
        clients.push(GpuClient { pid, id, time_ns });
      }
      Some(iter.is_valid())
    })?;
  }

  accelerators.is_valid().then_some(clients)
}

/// Runs `walk` (it adds items to `items` and returns whether the walk was consistent) up to
/// `attempts` times. Incomplete walks cannot provide baselines for the next interval.
fn walk_until_consistent<T>(
  items: &mut Vec<T>,
  attempts: usize,
  mut walk: impl FnMut(&mut Vec<T>) -> Option<bool>,
) -> Option<()> {
  for _ in 0..attempts {
    let start = items.len();
    let complete = walk(items);
    if complete == Some(true) {
      return Some(());
    }
    items.truncate(start);
    complete?;
  }
  None
}

/// Pairs registry clients with the PID, lifetime and UID that were verified around the read.
type GpuOwner = (i32, Identity, u32);

#[derive(Default)]
struct GpuTimes {
  /// The verified owner of each client and its reading in the immediately previous interval.
  /// Keep the owner even if its counter is absent, so reused PIDs cannot adopt old clients.
  previous: HashMap<u64, (GpuOwner, Option<u64>)>,
}

impl GpuTimes {
  fn reset_rates(&mut self) {
    for (_, time_ns) in self.previous.values_mut() {
      *time_ns = None;
    }
  }

  /// Sum the gains of each PID's current clients separately. A client disappearing cannot subtract
  /// time from its remaining siblings. The individual Terminal table keeps the measured portion;
  /// new or unreadable clients leave the complete rate unavailable.
  fn update(
    &mut self,
    clients: Option<Vec<GpuClient>>,
    owners: &HashMap<i32, (Identity, u32)>,
  ) -> HashMap<i32, GpuDelta> {
    let Some(clients) = clients else {
      self.reset_rates();
      return HashMap::new();
    };
    let mut seen = HashMap::new();
    for &GpuClient { pid, id, time_ns } in &clients {
      if let Some(id) = id
        && seen.insert(id, (pid, time_ns)).is_some_and(|previous| previous != (pid, time_ns))
      {
        self.reset_rates();
        return HashMap::new();
      }
    }
    let mut previous = mem::take(&mut self.previous);
    let mut gains = HashMap::<i32, GpuDelta>::new();
    for (id, (pid, time_ns)) in seen {
      let old = previous.remove(&id);
      let owner = owners.get(&pid).map(|&(identity, uid)| (pid, identity, uid));
      // XNU advances Identity.version on exec. It remains the same process lifetime, with a
      // fresh baseline on the new image. A reused PID or changed UID cannot inherit the entry.
      let established = match (old, owner) {
        (Some(((old_pid, old_identity, old_uid), _)), Some((pid, identity, uid)))
          if (old_pid, old_identity.unique, old_uid) != (pid, identity.unique, uid) =>
        {
          (old_pid, old_identity, old_uid)
        }
        (_, Some(owner)) => owner,
        (Some((old_owner, _)), None) => old_owner,
        (None, None) => continue,
      };
      if owner == Some(established) {
        self.previous.insert(id, (established, time_ns));
      } else {
        self.previous.insert(id, (established, None));
        gains.entry(established.0).or_insert(GpuDelta::EMPTY).record(None);
        if pid > 0 {
          gains.entry(pid).or_insert(GpuDelta::EMPTY).record(None);
        }
        continue;
      }
      let gain = old
        .filter(|(old_owner, _)| owner == Some(*old_owner))
        .and_then(|(_, old_ns)| time_ns?.checked_sub(old_ns?));
      gains.entry(pid).or_insert(GpuDelta::EMPTY).record(gain);
    }
    for GpuClient { pid, id, .. } in clients {
      if id.is_none() && owners.contains_key(&pid) {
        gains.entry(pid).or_insert(GpuDelta::EMPTY).record(None);
      }
    }
    gains
  }
}

// MARK: Sampler

/// CPU % of a `ps` row from its CPU time `cpu_ns` at `now_ns` and its earlier `(time, CPU time)`
/// snapshots, oldest first: the average since the oldest one. Zero without a snapshot, and over
/// the short warm-up of a new sampler (from its first sample, at time 0, to the next), which is
/// skipped; a process that shows up later gets a rate on its second sample, as libproc rows do.
fn averaged_cpu_pct(history: &[(u64, u64)], now_ns: u64, cpu_ns: u64) -> f32 {
  match history {
    [(0, _)] => 0.0,
    [(time, cpu), ..] if now_ns > *time && cpu_ns >= *cpu => {
      ((cpu_ns - cpu) as f64 / (now_ns - time) as f64 * 100.0) as f32
    }
    _ => 0.0,
  }
}

/// A process seen on the previous tick.
struct Known {
  identity: Option<Identity>,
  instance: String,
  counters: Counters,
  /// Changes on exec (unless cut to the same 15 bytes), invalidates `name` and `path`.
  comm: String,
  name: String,
  /// Executable path, empty when it wasn't readable; a different one is a different process.
  path: String,
  /// `ps` rows: `(time, CPU time)` of the last `PS_CPU_INTERVALS` ticks, oldest first.
  cpu_history: VecDeque<(u64, u64)>,
}

/// Samples every process: libproc for those it can read, `ps` for the rest.
pub struct ProcSampler {
  ownership: Ownership,
  timebase: (u32, u32),
  flavor: c_int,
  pids: Vec<i32>,
  known: HashMap<i32, Known>,
  users: HashMap<u32, String>,
  last: Option<Instant>,
  gpu: GpuTimes,
  /// Time since the first sample, in ns.
  clock_ns: u64,
}

impl ProcSampler {
  pub fn new() -> Self {
    let mut info = MachTimebaseInfo::default();
    let timebase = match unsafe { mach_timebase_info(&mut info) } {
      0 if info.numer != 0 && info.denom != 0 => (info.numer, info.denom),
      _ => (1, 1),
    };

    // rusage_info_v6 (with the energy counter) needs macOS 13+, older systems get v4.
    let own_pid = std::process::id() as i32;
    let flavor =
      if rusage(own_pid, RUSAGE_INFO_V6).is_some() { RUSAGE_INFO_V6 } else { RUSAGE_INFO_V4 };

    Self {
      ownership: Ownership::new(),
      timebase,
      flavor,
      pids: Vec::new(),
      known: HashMap::new(),
      users: HashMap::new(),
      last: None,
      gpu: GpuTimes::default(),
      clock_ns: 0,
    }
  }

  /// Pause rates without replacing confirmed process instances or application ownership IDs.
  pub(crate) fn reset_rates(&mut self) {
    self.last = None;
    self.clock_ns = 0;
    self.gpu.reset_rates();
    for known in self.known.values_mut() {
      known.cpu_history.clear();
    }
  }

  /// CPU and power are rates since the previous call; the first call reports them as zero.
  pub fn sample(&mut self) -> Vec<ProcInfo> {
    let now = Instant::now();
    let elapsed_ns = self.last.map_or(0, |last| now.duration_since(last).as_nanos() as u64);
    self.last = Some(now);
    list_pids(&mut self.pids);
    // Bracket every source (including ps and GPU clients) to avoid attaching a new PID's
    // executable to the previous process's UID/counters. An unsupported ABI remains unowned.
    let identities: HashMap<_, _> =
      self.pids.iter().map(|&pid| (pid, proc_groups::identity(pid))).collect();
    let gpu_clients = read_gpu_clients();
    let mut rows = Vec::with_capacity(self.pids.len());
    let mut unreadable = Vec::new();
    for &pid in &self.pids {
      match read_libproc(pid, self.flavor, self.timebase) {
        Some(raw) => rows.push(raw),
        None => unreadable.extend(real_uid(pid).map(|ruid| (pid, ruid))),
      }
    }

    if !unreadable.is_empty() {
      let users = &mut self.users;
      let name = |uid| users.entry(uid).or_insert_with(|| user_name(uid)).clone();
      rows = merge(rows, run_ps(&ps_selection(&unreadable, unsafe { libc::getuid() }, name)));
    }
    rows.retain_mut(|raw| {
      // every tick, not only for new pids: the start time and `comm` can stay the same across an
      // exec (about 1 ms for 800 processes)
      raw.path = exe_path(raw.pid);
      let before = identities.get(&raw.pid).copied().flatten();
      let candidate =
        raw.path.as_deref().map_or(before.is_some(), |path| self.ownership.candidate(path));
      raw.coalition = candidate.then(|| proc_groups::coalition(raw.pid)).flatten();
      finish_identity(raw, before, proc_groups::identity(raw.pid))
    });
    let gpu_owners =
      rows.iter().filter_map(|row| Some((row.pid, (row.identity?, row.uid)))).collect();
    let gpu = self.gpu.update(gpu_clients, &gpu_owners);
    for raw in &mut rows {
      raw.gpu_delta = gpu.get(&raw.pid).copied().unwrap_or_default();
    }
    self.update(rows, elapsed_ns)
  }

  pub(crate) fn snapshot(rows: &[ProcInfo], sampled: Instant) -> ProcessSnapshot {
    ProcessSnapshot {
      groups: proc_groups::groups(rows),
      rows: rows
        .iter()
        .map(|row| DashboardProc {
          pid: row.pid,
          name: row.name.clone(),
          cpu_pct: row.meta.known.0.then_some(row.cpu_pct).and_then(proc_groups::measured),
          gpu_pct: row.meta.known.1.then_some(row.gpu_pct).and_then(proc_groups::measured),
          mem_bytes: row.mem_bytes,
        })
        .collect(),
      sampled,
    }
  }

  #[cfg(test)]
  pub(crate) fn dashboard_rows(rows: Vec<ProcInfo>) -> Vec<DashboardProc> {
    rows
      .into_iter()
      .map(|row| {
        let (cpu, gpu) = row.meta.known;
        DashboardProc {
          pid: row.pid,
          name: row.name,
          cpu_pct: cpu.then_some(row.cpu_pct).and_then(proc_groups::measured),
          gpu_pct: gpu.then_some(row.gpu_pct).and_then(proc_groups::measured),
          mem_bytes: row.mem_bytes,
        }
      })
      .collect()
  }

  /// Rates against the previous tick (CPU of `ps` rows over the last `PS_CPU_INTERVALS` ticks);
  /// a process is the same while its pid, start time, command and executable path stay the same.
  /// A path that isn't readable on this tick keeps the last one.
  fn update(&mut self, rows: Vec<Raw>, elapsed_ns: u64) -> Vec<ProcInfo> {
    let mut procs = Vec::with_capacity(rows.len());
    self.clock_ns += elapsed_ns;

    let observations: Vec<_> = rows
      .iter()
      .map(|raw| {
        let path = raw.identity.and(raw.path.as_deref());
        (raw.uid, path, raw.coalition)
      })
      .collect();
    let apps = self.ownership.applications(&observations);

    for (raw, app) in rows.into_iter().zip(apps) {
      let previous = self.known.remove(&raw.pid);
      // Lifetime identity survives a temporary libproc/ps switch even when its rate baseline
      // cannot.
      let instance = previous
        .as_ref()
        .filter(|prev| raw.identity.is_some() && prev.identity == raw.identity)
        .map_or_else(|| self.ownership.fresh(), |prev| prev.instance.clone());
      let prev = previous.filter(|prev| {
        prev.counters.start == raw.counters.start
          && prev.identity == raw.identity
          && prev.comm == raw.comm
          && raw.path.as_ref().is_none_or(|path| *path == prev.path)
      });
      let mut usage = usage(prev.as_ref().map(|prev| &prev.counters), &raw.counters, elapsed_ns);
      let ready = prev.as_ref().is_some_and(|prev| {
        elapsed_ns > 0 && raw.counters.cpu_ns >= prev.counters.cpu_ns
          && !matches!((prev.counters.energy_nj, raw.counters.energy_nj), (Some(a), Some(b)) if b < a)
      });
      let gpu_ready = ready && raw.identity.is_some();
      let gpu_pct = if gpu_ready {
        (raw.gpu_delta.ns as f64 / elapsed_ns as f64 * 100.0).min(100.0) as f32
      } else {
        0.0
      };
      let mut cpu_available = ready;
      let (name, path, mut cpu_history) = match prev {
        Some(prev) => (prev.name, prev.path, prev.cpu_history),
        None => {
          let name = raw.path.as_deref().and_then(basename).map(str::to_string);
          (name.unwrap_or(raw.fallback), raw.path.unwrap_or_default(), VecDeque::new())
        }
      };
      if raw.ps {
        let cpu_ns = raw.counters.cpu_ns;
        let history = cpu_history.make_contiguous();
        cpu_available &= !matches!(history, [(0, _)])
          && history.first().is_some_and(|&(time, cpu)| self.clock_ns > time && cpu_ns >= cpu);
        usage.cpu_pct = averaged_cpu_pct(history, self.clock_ns, cpu_ns);
        cpu_history.push_back((self.clock_ns, cpu_ns));
        if cpu_history.len() > PS_CPU_INTERVALS {
          cpu_history.pop_front();
        }
      }
      let user = self.users.entry(raw.uid).or_insert_with(|| user_name(raw.uid)).clone();

      procs.push(ProcInfo {
        pid: raw.pid,
        name: name.clone(),
        path: path.clone(),
        user,
        cpu_pct: usage.cpu_pct,
        cpu_time_ns: raw.counters.cpu_ns,
        mem_bytes: raw.mem_bytes,
        power_w: usage.power_w,
        gpu_pct,
        started: raw.started,
        meta: ProcMeta {
          instance: instance.clone(),
          app,
          known: (raw.identity.is_some() && cpu_available, gpu_ready && raw.gpu_delta.complete),
          identity: raw.identity,
        },
      });
      let counters = raw.counters;
      self.known.insert(
        raw.pid,
        Known {
          identity: raw.identity,
          instance,
          counters,
          comm: raw.comm,
          name,
          path,
          cpu_history,
        },
      );
    }

    // PID enumeration and the libproc/ps merge produce one row per PID.
    if self.known.len() > procs.len() {
      let alive: HashSet<_> = procs.iter().map(|row| row.pid).collect();
      self.known.retain(|pid, _| alive.contains(pid));
    }
    procs
  }
}

#[cfg(test)]
mod tests {
  use std::hint::black_box;
  use std::time::Duration;

  use super::*;

  const SEC: u64 = 1_000_000_000;
  /// Pids of made-up processes.
  const A: i32 = 1_000_001;
  const B: i32 = 1_000_002;

  #[test]
  fn command_line_uses_exact_arguments_and_does_not_read_environment() {
    let cases: &[(i32, &[u8], Option<&str>)] = &[
      (2, b"/bin/ls\0ls\0-l\0KEY=1\0", Some("ls -l")),
      (2, b"/bin/ls\0\0-l\0KEY=1\0", Some(" -l")),
      (0, b"/bin/ls\0KEY=1\0", Some("")),
      (-1, b"/bin/ls\0KEY=1\0", None),
      (2, b"/bin/ls\0ls\0-l", None),
      (1, b"/bin/sleep\0sleep\0", None),
    ];
    for (argc, rest, expected) in cases {
      let buffer = [&argc.to_ne_bytes(), *rest].concat();
      assert_eq!(parse_args(&buffer).as_deref(), *expected);
    }
  }

  fn counters(cpu_ns: u64, energy_nj: Option<u64>) -> Counters {
    Counters { start: 42, cpu_ns, energy_nj }
  }

  #[test]
  fn native_pid_enumeration_marks_errors_and_full_buffers_incomplete() {
    for (count, complete, length) in
      [(-1, false, 0), (0, false, 0), (2, true, 2), (4, false, 4), (8, false, 4)]
    {
      let mut pids = vec![1, 2, 3, 4];
      assert_eq!(finish_pids(&mut pids, count), complete);
      assert_eq!(pids.len(), length);
    }
  }

  #[test]
  fn rusage_layout_matches_sdk() {
    assert_eq!(mem::size_of::<rusage_info_v6>(), 464);
    assert_eq!(mem::offset_of!(rusage_info_v6, ri_flags), mem::size_of::<libc::rusage_info_v4>());
    assert_eq!(mem::offset_of!(rusage_info_v6, ri_energy_nj), 336);
  }

  #[test]
  fn cpu_and_power_rates() {
    // one busy core is 100 %, as in Activity Monitor; nJ per ns is W
    let busy = usage(Some(&counters(5 * SEC, Some(SEC))), &counters(6 * SEC, Some(2 * SEC)), SEC);
    assert_eq!(busy, Usage { cpu_pct: 100.0, power_w: Some(1.0) });
    let two_cores = usage(Some(&counters(0, Some(0))), &counters(SEC, Some(SEC)), SEC / 2);
    assert_eq!((two_cores.cpu_pct, two_cores.power_w), (200.0, Some(2.0)));
    assert_eq!(usage(Some(&counters(0, None)), &counters(SEC, None), SEC).power_w, None);
    // an energy counter showing up reads zero
    assert_eq!(usage(Some(&counters(0, None)), &counters(SEC, Some(SEC)), SEC).power_w, Some(0.0));

    // a first sample, a reused pid (another start time), a counter going backwards or no time
    // passed: idle instead of a spike
    let idle = Usage { cpu_pct: 0.0, power_w: Some(0.0) };
    let cur = counters(100 * SEC, Some(100 * SEC));
    assert_eq!(usage(None, &cur, SEC), idle);
    assert_eq!(usage(Some(&counters(0, Some(0))), &Counters { start: 43, ..cur }, SEC), idle);
    assert_eq!(usage(Some(&counters(200 * SEC, Some(0))), &cur, SEC), idle);
    assert_eq!(usage(Some(&counters(0, Some(200 * SEC))), &cur, SEC), idle);
    assert_eq!(usage(Some(&counters(0, Some(0))), &cur, 0), idle);
  }

  #[test]
  fn gpu_time_follows_individual_clients_and_rewarms_after_missing_data() {
    let mut gpu = GpuTimes::default();
    let id = Identity { unique: A as u64, version: 1 };
    let mut owners = HashMap::from([(A, (id, 501))]);
    let client = |id, time_ns| GpuClient { pid: A, id: Some(id), time_ns };
    let tick = |gpu: &mut GpuTimes, clients, owners: &HashMap<_, _>| {
      let delta = gpu.update(Some(clients), owners).remove(&A).unwrap();
      (delta.ns, delta.complete)
    };
    assert_eq!(
      tick(&mut gpu, vec![client(1, Some(200)), client(2, Some(20))], &owners),
      (0, false)
    );
    // Client 1 closes, but client 2 is still busy. Exact duplicate observations don't double count.
    let busy = vec![client(2, Some(25)), client(2, Some(25))];
    assert_eq!(tick(&mut gpu, busy, &owners), (5, true));
    assert_eq!(tick(&mut gpu, vec![client(2, Some(25))], &owners), (0, true));
    // A new client enters with accumulated time. Do not treat its old time as interval activity.
    assert_eq!(
      tick(&mut gpu, vec![client(2, Some(30)), client(3, Some(1000))], &owners),
      (5, false)
    );
    assert_eq!(
      tick(&mut gpu, vec![client(2, Some(35)), client(3, Some(1004))], &owners),
      (9, true)
    );
    assert_eq!(tick(&mut gpu, vec![client(2, Some(40)), client(3, None)], &owners), (5, false));
    assert_eq!(tick(&mut gpu, vec![client(2, Some(12))], &owners), (0, false));
    assert_eq!(tick(&mut gpu, vec![client(2, Some(13))], &owners), (1, true));
    assert_eq!(tick(&mut gpu, vec![client(2, None)], &owners), (0, false));
    assert_eq!(tick(&mut gpu, vec![client(2, Some(15))], &owners), (0, false));
    assert!(gpu.update(None, &owners).is_empty());
    assert_eq!(gpu.previous[&2].1, None);
    assert_eq!(tick(&mut gpu, vec![client(2, Some(60))], &owners), (0, false));
    assert_eq!(tick(&mut gpu, vec![client(2, Some(62))], &owners), (2, true));
    // A replacement process at the same PID cannot inherit a prior client's baseline.
    owners.insert(A, (Identity { unique: id.unique + 1, ..id }, 501));
    assert_eq!(tick(&mut gpu, vec![client(2, Some(70))], &owners), (0, false));
    assert_eq!(tick(&mut gpu, vec![client(2, Some(75))], &owners), (0, false));
    gpu.reset_rates();
    assert!(gpu.update(None, &owners).is_empty());
    let hidden = GpuClient { pid: 0, id: Some(2), time_ns: None };
    assert_eq!(tick(&mut gpu, vec![hidden, client(3, Some(75))], &owners), (0, false));
    assert_eq!(tick(&mut gpu, vec![client(2, Some(80))], &owners), (0, false));
    assert!(gpu.update(Some(Vec::new()), &owners).is_empty());
    assert!(gpu.previous.is_empty());
    assert_eq!(tick(&mut gpu, vec![client(3, Some(90))], &owners), (0, false));
    assert_eq!(tick(&mut gpu, vec![client(3, Some(91))], &owners), (1, true));
  }

  #[test]
  fn gpu_walk_discards_partial_reads_and_keeps_retries_bounded() {
    let mut seen = vec![1];
    let mut tries = 0;
    assert_eq!(
      walk_until_consistent(&mut seen, 3, |seen| {
        tries += 1;
        seen.push(tries + 1);
        Some(false)
      }),
      None
    );
    assert_eq!((tries, seen.as_slice()), (3, &[1][..]));
    assert_eq!(
      walk_until_consistent(&mut seen, 3, |seen| {
        tries += 1;
        seen.push(tries + 1);
        Some(tries == 5)
      }),
      Some(())
    );
    assert_eq!((tries, seen.as_slice()), (5, &[1, 6][..]));
  }

  #[test]
  fn ps_times() {
    let ms = |ms: u64| Some(ms * 1_000_000);
    assert_eq!(parse_ps_time("0:00.07"), ms(70));
    // minutes grow past 59: macOS never prints hours or days
    assert_eq!(parse_ps_time("1234:56.78"), ms((1234 * 60 + 56) * 1000 + 780));
    assert_eq!(parse_ps_time("0:05"), ms(5000));
    assert_eq!(parse_ps_time("0:00.123456789"), Some(123_456_789));

    let bad = [
      "",
      "abc",
      "5",
      "1:",
      "1:60.00",                 // seconds out of range
      "1:02:03",                 // hours: procps, not macOS
      "2-03:04:05",              // days: procps, not macOS
      "+1:02",                   // sign
      "1:02.",                   // empty fraction
      "1:02.1234567890",         // fraction past nanoseconds
      "1: 02",                   // space
      "9999999999999999999:00",  // overflow
      "99999999999999999999:00", // doesn't fit u64
    ];
    for s in bad {
      assert_eq!(parse_ps_time(s), None, "{s:?}");
    }
  }

  #[test]
  fn ps_lines() {
    let chrome = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome Helper (GPU)";
    let raw = parse_ps_line(&format!(" 2301   501 182976   1:02.50 {chrome}")).expect("valid");
    assert_eq!((raw.pid, raw.uid, raw.mem_bytes), (2301, 501, 182976 * 1024));
    let times = Counters { start: 0, cpu_ns: 62_500_000_000, energy_nj: None };
    assert_eq!(raw.counters, times);
    assert_eq!((raw.comm.as_str(), raw.fallback.as_str()), (chrome, "Google Chrome Helper (GPU)"));
    assert!(raw.ps);
    let raw = parse_ps_line("574\t0 2624 0:00.03 endpointsecurityd\n").expect("valid");
    assert_eq!((raw.pid, raw.uid, raw.fallback.as_str()), (574, 0, "endpointsecurityd"));
    // `nobody` is printed signed; its uid has the name
    let raw = parse_ps_line("  343    -2    192   0:00.03 /usr/libexec/dhcp6d").expect("valid");
    assert_eq!((raw.pid, raw.uid, user_name(raw.uid).as_str()), (343, 4294967294, "nobody"));
    assert_eq!(parse_ps_line("1 4294967294 1 0:00.01 cmd").map(|raw| raw.uid), Some(4294967294));

    let bad = [
      "",
      "garbage",
      "1 0 100 0:00.01",             // no command
      "x 0 100 0:00.01 cmd",         // pid
      "1 x 100 0:00.01 cmd",         // uid
      "1 -2147483649 1 0:00.01 cmd", // uid out of range
      "1 0 -100 0:00.01 cmd",        // rss
      "1 0 100 0:61.00 cmd",         // time
      "1 0 100 cmd",                 // missing column
      "PID UID RSS TIME COMM",       // header
    ];
    for line in bad {
      assert_eq!(parse_ps_line(line), None, "{line:?}");
    }
    let out = "  1 0 10 0:01.00 /sbin/launchd\nbad line\n\n 88 88 20 0:02.00 /usr/sbin/a b\n";
    let pids: Vec<i32> = parse_ps(out).iter().map(|raw| raw.pid).collect();
    assert_eq!(pids, [1, 88]);
  }

  fn row(pid: i32, cpu_ns: u64, energy_nj: Option<u64>, comm: &str) -> Raw {
    Raw {
      pid,
      identity: Some(Identity { unique: pid as u64, version: 1 }),
      coalition: None,
      uid: 0,
      mem_bytes: 1024,
      counters: Counters { start: 0, cpu_ns, energy_nj },
      gpu_delta: GpuDelta::default(),
      comm: comm.to_string(),
      path: None,
      fallback: comm.to_string(),
      ps: false,
      started: None,
    }
  }

  fn ps_row(pid: i32, cpu_ns: u64, comm: &str) -> Raw {
    Raw { ps: true, ..row(pid, cpu_ns, None, comm) }
  }

  #[test]
  fn ps_selects_other_users_by_name_and_the_rest_by_pid() {
    let names = HashMap::from([(0, "root"), (88, "_windowserver"), (501, "me"), (7, "a,b")]);
    let name = |uid: u32| names.get(&uid).map_or(uid.to_string(), |name| name.to_string());
    // 501 is the own real user: its setuid `login` is unreadable, its other processes aren't
    let procs = [(1, 0), (427, 88), (431, 0), (83402, 501), (600, 12345), (601, 7), (602, 88)];
    let select = ps_selection(&procs, 501, name);
    assert_eq!(select, ["-U", "_windowserver,root", "-p", "83402,600,601"]);

    assert_eq!(ps_selection(&[(1, 0)], 501, name), ["-U", "root"]);
    assert_eq!(ps_selection(&[(83402, 501)], 501, name), ["-p", "83402"]);
    assert!(ps_selection(&[], 501, name).is_empty());
  }

  #[test]
  fn merge_prefers_libproc() {
    let libproc = vec![row(10, SEC, Some(SEC), "libproc"), row(11, 0, Some(0), "own")];
    let ps = vec![row(1, 0, None, "launchd"), row(10, 5 * SEC, None, "ps"), row(12, 0, None, "x")];
    let merged = merge(libproc.clone(), ps);

    let pids: Vec<i32> = merged.iter().map(|raw| raw.pid).collect();
    assert_eq!(pids, [10, 11, 1, 12]);
    assert_eq!(merged[..2], libproc[..]);
  }

  #[test]
  fn update_rates_names_and_users() {
    // rows without a path take their name from the fallback.
    let mut sampler = ProcSampler::new();

    let first = sampler.update(vec![row(A, SEC, None, "a"), row(B, 0, Some(0), "b")], 0);
    assert_eq!(first.len(), 2);
    assert_eq!((first[0].cpu_pct, first[0].power_w), (0.0, None));
    assert_eq!((first[1].cpu_pct, first[1].power_w), (0.0, Some(0.0)));
    assert_eq!((first[0].name.as_str(), first[0].path.as_str()), ("a", ""));
    assert_eq!(first[0].user, "root");

    let second = sampler.update(vec![row(A, 2 * SEC, None, "a"), row(B, SEC, Some(SEC), "b")], SEC);
    assert_eq!((second[0].cpu_pct, second[0].power_w), (100.0, None)); // no energy counter
    assert_eq!((second[1].cpu_pct, second[1].power_w), (100.0, Some(1.0)));
    assert_eq!((second[0].cpu_time_ns, second[1].cpu_time_ns), (2 * SEC, SEC)); // the totals

    // A new command under the same pid is a new process: no spike, fresh name.
    let third = sampler.update(vec![row(A, 9 * SEC, None, "c")], SEC);
    assert_eq!(third[0].cpu_pct, 0.0);
    assert_eq!(third[0].name, "c");
    assert_eq!(sampler.known.len(), 1); // gone processes are forgotten
  }

  #[test]
  fn exec_with_the_same_cut_command_changes_the_path() {
    // libproc cuts the command to 15 bytes, and the start time stays across an exec: only the
    // path tells the two executables apart
    let helper = "/Apps/Google Chrome Helper";
    let gpu = "/Apps/Google Chrome Helper (GPU)";
    let at = |path: Option<&str>, cpu_ns: u64| Raw {
      path: path.map(str::to_string),
      ..row(A, cpu_ns, None, "Google Chrome H")
    };
    // name, path and CPU % of the one row
    let shown = |p: &[ProcInfo]| (p[0].name.clone(), p[0].path.clone(), p[0].cpu_pct);
    let mut sampler = ProcSampler::new();

    let first = sampler.update(vec![at(Some(helper), 0)], 0);
    assert_eq!(shown(&first), ("Google Chrome Helper".into(), helper.into(), 0.0));
    let same = sampler.update(vec![at(Some(helper), SEC)], SEC);
    assert_eq!(shown(&same), ("Google Chrome Helper".into(), helper.into(), 100.0));

    // the other executable: its own name and path, no spike from the CPU time before the exec
    let exec = sampler.update(vec![at(Some(gpu), 5 * SEC)], SEC);
    assert_eq!(shown(&exec), ("Google Chrome Helper (GPU)".into(), gpu.into(), 0.0));

    // a path that isn't readable for a tick keeps the last one
    let unreadable = sampler.update(vec![at(None, 6 * SEC)], SEC);
    assert_eq!(shown(&unreadable), ("Google Chrome Helper (GPU)".into(), gpu.into(), 100.0));
  }

  #[test]
  fn ps_rows_average_cpu_over_three_intervals() {
    let mut sampler = ProcSampler::new();
    // (elapsed, CPU time of A from ps, CPU time of B from libproc), all in 10 ms
    let ticks = [(0, 0, 0), (25, 1, 1), (100, 1, 2), (100, 2, 4), (100, 2, 6), (100, 6, 8)];
    let ms = |tens: u64| tens * 10_000_000;
    let cpu: Vec<(f32, f32)> = ticks
      .iter()
      .map(|&(elapsed, a, b)| {
        let rows = vec![ps_row(A, ms(a), "a"), row(B, ms(b), Some(0), "b")];
        let procs = sampler.update(rows, ms(elapsed));
        (procs[0].cpu_pct, procs[1].cpu_pct)
      })
      .collect();

    // libproc: every interval on its own; ps: nothing for the baseline and the 250 ms warm-up
    // (a 10 ms step there reads 4 %), then the average since up to 3 intervals back
    let pct = |tens: u64, over: u64| (tens as f64 / over as f64 * 100.0) as f32;
    let expected =
      [(0.0, 0.0), (0.0, 4.0), (pct(1, 125), 1.0), (pct(2, 225), 2.0), (pct(1, 300), 2.0)];
    assert_eq!(cpu[..5], expected);
    assert_eq!(cpu[5].0, pct(5, 300), "the oldest interval left the average");

    // a reused pid starts over, and, past the warm-up, gets a rate on its second sample, as a
    // libproc row does
    let procs = sampler.update(vec![ps_row(A, ms(1), "other")], ms(100));
    assert_eq!(procs[0].cpu_pct, 0.0);
    let procs = sampler.update(vec![ps_row(A, ms(3), "other")], ms(100));
    assert_eq!(procs[0].cpu_pct, pct(2, 100));
  }

  #[test]
  fn dashboard_rates_require_identity_baselines_and_readable_gpu_counters() {
    let mut sampler = ProcSampler::new();
    let raw =
      |cpu, ns, complete| Raw { gpu_delta: GpuDelta { ns, complete }, ..row(A, cpu, None, "a") };
    let tick = |sampler: &mut ProcSampler, raw, elapsed| {
      let rows = sampler.update(vec![raw], elapsed);
      let old_gpu = rows[0].gpu_pct;
      (ProcSampler::dashboard_rows(rows).remove(0), old_gpu)
    };
    let (first, _) = tick(&mut sampler, raw(0, 0, true), 0);
    assert_eq!((first.cpu_pct, first.gpu_pct), (None, None));
    let (busy, _) = tick(&mut sampler, raw(2 * SEC, SEC / 2, true), SEC);
    assert_eq!((busy.cpu_pct, busy.gpu_pct), (Some(200.0), Some(50.0)));
    let (idle, _) = tick(&mut sampler, raw(2 * SEC, 0, true), SEC);
    assert_eq!((idle.cpu_pct, idle.gpu_pct), (Some(0.0), Some(0.0)));
    let (unreadable, old_gpu) = tick(&mut sampler, raw(3 * SEC, SEC / 2, false), SEC);
    assert_eq!(old_gpu, 50.0, "individual Terminal rows keep measured partial GPU activity");
    assert_eq!((unreadable.cpu_pct, unreadable.gpu_pct), (Some(100.0), None));
    assert_eq!(tick(&mut sampler, raw(4 * SEC, 2 * SEC, true), SEC).0.gpu_pct, Some(100.0));
    assert_eq!(tick(&mut sampler, raw(5 * SEC, 0, false), SEC).0.gpu_pct, None);
    let (reset, _) = tick(&mut sampler, raw(0, 0, true), SEC);
    assert_eq!((reset.cpu_pct, reset.gpu_pct), (None, None));
    let (exec, _) = tick(&mut sampler, Raw { comm: "other".into(), ..raw(SEC, SEC, true) }, SEC);
    assert_eq!((exec.cpu_pct, exec.gpu_pct), (None, None));
    let json = serde_json::to_value(busy).unwrap();
    assert_eq!(json.as_object().unwrap().len(), 5);
    for field in ["path", "user", "started", "power_w"] {
      assert!(json.get(field).is_none());
    }
  }

  #[test]
  fn dashboard_ps_warmup_and_new_processes_remain_unknown() {
    let mut sampler = ProcSampler::new();
    for (index, expected) in [None, None, Some(100.0)].into_iter().enumerate() {
      let rows =
        sampler.update(vec![ps_row(A, index as u64 * SEC, "a")], if index == 0 { 0 } else { SEC });
      let row = ProcSampler::dashboard_rows(rows).remove(0);
      assert_eq!((row.cpu_pct, row.gpu_pct), (expected, None));
    }
    let rows = sampler.update(vec![ps_row(B, 10 * SEC, "new")], SEC);
    let row = ProcSampler::dashboard_rows(rows).remove(0);
    assert_eq!((row.cpu_pct, row.gpu_pct), (None, None));
    let rows = sampler.update(vec![ps_row(B, 11 * SEC, "new")], SEC);
    assert_eq!(ProcSampler::dashboard_rows(rows)[0].cpu_pct, Some(100.0));
  }

  #[test]
  fn changing_native_identity_drops_a_raced_row_and_resets_same_path_exec() {
    let mut raced = row(A, SEC, None, "same");
    let before = raced.identity;
    let changed = Some(Identity { version: 2, ..before.unwrap() });
    let mut rows = vec![raced.clone()];
    rows.retain_mut(|raw| finish_identity(raw, before, changed));
    assert!(rows.is_empty(), "old UID/counters must not be paired with the new executable");
    assert!(finish_identity(&mut raced, before, None));
    assert!(raced.identity.is_none(), "an incomplete identity read is unowned");

    let mut sampler = ProcSampler::new();
    let input = |identity, cpu| Raw {
      identity,
      path: Some("/Apps/Browser.app/Contents/MacOS/Browser".into()),
      ..row(A, cpu, None, "same")
    };
    let first = sampler.update(vec![input(before, 0)], 0).remove(0);
    let next = sampler.update(vec![input(before, SEC)], SEC).remove(0);
    assert_eq!(first.meta.instance, next.meta.instance);
    assert_eq!(first.meta.app, next.meta.app);
    assert_eq!(next.meta.known, (true, false));
    let exec = sampler.update(vec![input(changed, 2 * SEC)], SEC).remove(0);
    assert_ne!(next.meta.instance, exec.meta.instance);
    assert_eq!(exec.meta.known, (false, false));
    assert_eq!(exec.cpu_pct, 0.0);
    let reused = Some(Identity { unique: before.unwrap().unique + 1, version: 3 });
    let reused = sampler.update(vec![input(reused, 4 * SEC)], SEC).remove(0);
    assert_ne!(exec.meta.instance, reused.meta.instance);
    assert_eq!(reused.meta.known, (false, false));
  }

  #[test]
  fn unreadable_identity_and_fresh_path_do_not_reuse_cached_ownership() {
    let mut sampler = ProcSampler::new();
    let input = |identity, path: Option<&str>, cpu| Raw {
      identity,
      path: path.map(str::to_string),
      ..row(A, cpu, None, "same")
    };
    let native = row(A, 0, None, "same").identity;
    let path = "/Apps/Browser.app/Contents/MacOS/Browser";
    let first = sampler.update(vec![input(native, Some(path), 0)], 0).remove(0);
    assert!(first.meta.app.is_some());
    let unavailable = sampler.update(vec![input(native, None, SEC)], SEC).remove(0);
    assert_eq!(unavailable.path, path, "old display-path behavior remains compatible");
    assert!(unavailable.meta.app.is_none(), "ownership requires this tick's path evidence");
    let first = sampler.update(vec![input(None, Some(path), 2 * SEC)], SEC).remove(0);
    let second = sampler.update(vec![input(None, Some(path), 3 * SEC)], SEC).remove(0);
    assert_ne!(first.meta.instance, second.meta.instance);
    assert!(second.meta.app.is_none());
    assert_eq!(second.meta.known, (false, false));
    assert_eq!(second.cpu_pct, 100.0, "the raw TUI fallback still has its prior rate semantics");
    let grouped = proc_groups::groups(std::slice::from_ref(&second));
    let flat = ProcSampler::dashboard_rows(vec![second]).remove(0);
    assert_eq!((flat.cpu_pct, flat.gpu_pct), (grouped[0].cpu_pct, grouped[0].gpu_pct));
    assert_eq!((grouped[0].cpu_known, grouped[0].gpu_known), (0, 0));
  }

  #[test]
  fn review_regression_source_fallback_keeps_instance_but_resets_rate_baselines() {
    let path = "/Apps/Browser.app/Contents/MacOS/Browser";
    let input = |cpu| Raw {
      path: Some(path.into()),
      counters: Counters { start: 42, ..row(A, cpu, Some(cpu), "Browser").counters },
      ..row(A, cpu, Some(cpu), "Browser")
    };
    let fallback = |cpu| Raw {
      ps: true,
      comm: path.into(),
      counters: Counters { start: 0, energy_nj: None, ..input(cpu).counters },
      ..input(cpu)
    };
    let mut sampler = ProcSampler::new();
    let first = sampler.update(vec![input(0)], 0).remove(0);
    let busy = sampler.update(vec![input(SEC)], SEC).remove(0);
    assert_eq!(first.meta.instance, busy.meta.instance);
    assert!(busy.meta.known.0);
    let ps = sampler.update(vec![fallback(2 * SEC)], SEC).remove(0);
    assert_eq!(busy.meta.instance, ps.meta.instance);
    assert!(!ps.meta.known.0 && ps.cpu_pct == 0.0);
    let back = sampler.update(vec![input(3 * SEC)], SEC).remove(0);
    assert_eq!(ps.meta.instance, back.meta.instance);
    assert_eq!(first.meta.app, back.meta.app);
    assert!(!back.meta.known.0 && back.cpu_pct == 0.0);
    let busy = sampler.update(vec![input(4 * SEC)], SEC).remove(0);
    assert_eq!(back.meta.instance, busy.meta.instance);
    assert!(busy.meta.known.0);
  }

  #[test]
  fn resetting_rates_preserves_confirmed_application_and_instance_ids_but_not_paused_time() {
    let path = "/Apps/Browser.app/Contents/MacOS/Browser";
    let input = |cpu, ps| Raw {
      path: Some(path.into()),
      ps,
      gpu_delta: GpuDelta { ns: SEC, complete: true },
      ..row(A, cpu, Some(cpu), "Browser")
    };
    for ps in [false, true] {
      let mut sampler = ProcSampler::new();
      let first = sampler.update(vec![input(0, ps)], 0).remove(0);
      let _ = sampler.update(vec![input(SEC, ps)], SEC);
      let _ = sampler.update(vec![input(2 * SEC, ps)], SEC);
      sampler.last = Some(Instant::now());
      sampler.reset_rates();
      assert!(sampler.last.is_none());
      assert!(sampler.known.values().all(|known| known.cpu_history.is_empty()));
      let resumed = sampler.update(vec![input(100 * SEC, ps)], 0).remove(0);
      assert_eq!(first.meta.instance, resumed.meta.instance);
      assert_eq!(first.meta.app, resumed.meta.app);
      assert_eq!((resumed.cpu_pct, resumed.gpu_pct, resumed.power_w), (0.0, 0.0, Some(0.0)));
      assert_eq!(resumed.meta.known, (false, false));
      let next = sampler.update(vec![input(101 * SEC, ps)], SEC).remove(0);
      assert_eq!(resumed.meta.instance, next.meta.instance);
      if !ps {
        assert_eq!((next.cpu_pct, next.gpu_pct), (100.0, 100.0));
        assert_eq!(next.meta.known, (true, true));
      }
      let mut reused = input(102 * SEC, ps);
      reused.identity.as_mut().unwrap().unique += 1;
      sampler.reset_rates();
      let reused = sampler.update(vec![reused], 0).remove(0);
      assert_ne!(next.meta.instance, reused.meta.instance);
      assert_eq!(reused.meta.known, (false, false));
    }
  }

  #[test]
  fn unconfirmed_sampler_observations_do_not_assign_xpc_and_recovery_is_local() {
    let app = "/Apps/Browser.app/Contents/MacOS/Browser";
    let other = "/Apps/Other.app/Contents/MacOS/Other";
    let xpc = "/System/Services/worker.xpc/Contents/MacOS/worker";
    let input = |pid, path: Option<&str>| Raw {
      path: path.map(str::to_string),
      coalition: Some([30, 31]),
      ..row(pid, 0, None, "worker")
    };
    let mut sampler = ProcSampler::new();
    sampler.ownership.set_default_for_test(Some([1, 3]));
    for unavailable in [None, Some(other)] {
      let mut unknown = input(B, unavailable);
      if unavailable.is_some() {
        let before = unknown.identity;
        assert!(finish_identity(&mut unknown, before, None));
      }
      let rows = sampler.update(vec![input(A, Some(app)), unknown, input(B + 1, Some(xpc))], SEC);
      assert!(rows[0].meta.app.is_some());
      assert!(rows[1].meta.app.is_none() && rows[2].meta.app.is_none());
    }
    let recovered = sampler.update(vec![input(A, Some(app)), input(B + 1, Some(xpc))], SEC);
    assert_eq!(recovered[0].meta.app, recovered[1].meta.app);
  }

  #[test]
  #[ignore = "opt-in rootless process ownership probe; prints only application names and PIDs"]
  fn rootless_process_grouping_probe() {
    let mut sampler = ProcSampler::new();
    let own = std::process::id() as i32;
    assert!(
      proc_groups::identity(own).is_some(),
      "optional identity ABI is unavailable on this host"
    );
    let _ = sampler.sample();
    std::thread::sleep(Duration::from_millis(250));
    let rows = sampler.sample();
    let grouped = proc_groups::groups(&rows);
    let members: Vec<_> = grouped.iter().flat_map(|group| &group.members).collect();
    assert_eq!(members.len(), rows.len());
    assert_eq!(members.iter().map(|member| member.pid).collect::<HashSet<_>>().len(), rows.len());
    assert!(members.iter().all(|member| !member.instance.is_empty()));
    let flat = ProcSampler::dashboard_rows(rows);
    let flat = serde_json::to_value(flat).unwrap();
    for group in &grouped {
      let member_rows: Vec<_> = flat
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| {
          group.members.iter().any(|member| row["pid"].as_i64() == Some(i64::from(member.pid)))
        })
        .collect();
      assert_eq!(
        group.cpu_known,
        member_rows.iter().filter(|row| !row["cpu_pct"].is_null()).count()
      );
      assert_eq!(
        group.gpu_known,
        member_rows.iter().filter(|row| !row["gpu_pct"].is_null()).count()
      );
      if group.kind == proc_groups::GroupKind::Application {
        eprintln!(
          "app={:?} members={:?}",
          group.name,
          group.members.iter().map(|member| member.pid).collect::<Vec<_>>()
        );
      }
    }
    eprintln!(
      "uid={} processes={} groups={}",
      unsafe { libc::geteuid() },
      members.len(),
      grouped.len()
    );
  }

  #[test]
  fn gpu_usage_distinguishes_unreadable_counters_from_an_empty_queue() {
    let wrong = CFString::from_static_string("not an AppUsage array").as_CFType();
    assert_eq!(app_usage_ns(&wrong), None);
    let entries = CFArray::from_CFTypes(&[wrong]);
    assert_eq!(app_usage_ns(&entries.as_CFType()), None);
    let empty: CFArray<CFType> = CFArray::from_CFTypes(&[]);
    assert_eq!(app_usage_ns(&empty.as_CFType()), Some(0));
  }

  #[test]
  fn samples_current_process() {
    let pid = std::process::id() as i32;
    let mut sampler = ProcSampler::new();

    let first = sampler.sample();
    let me = first.iter().find(|p| p.pid == pid).expect("own process is sampled");
    let exe = std::env::current_exe().unwrap();
    assert_eq!(me.path, exe.to_string_lossy(), "the full executable path");
    assert!(me.path.ends_with(&format!("/{}", me.name)));
    assert_eq!(me.user, user_name(unsafe { libc::geteuid() }));
    assert!(me.mem_bytes > 0);
    assert_eq!(me.cpu_pct, 0.0); // no baseline yet
    let info = bsd_info(pid).unwrap();
    assert_eq!(me.started, Some((info.pbi_start_tvsec, info.pbi_start_tvusec)));
    assert_eq!(sampler.known.len(), first.len()); // pids are unique

    // launchd belongs to another user, so it's only readable through ps.
    let launchd = first.iter().find(|p| p.pid == 1).expect("launchd is sampled");
    assert_eq!((launchd.name.as_str(), launchd.path.as_str()), ("launchd", "/sbin/launchd"));
    assert_eq!(launchd.user, "root");
    assert!(launchd.mem_bytes > 0);
    assert_eq!((launchd.power_w, launchd.started), (None, None));

    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(50) {
      black_box(started);
    }

    let second = sampler.sample();
    let me = second.iter().find(|p| p.pid == pid).expect("own process is sampled");
    assert!(me.cpu_pct > 0.0, "cpu_pct = {}", me.cpu_pct);
    assert!(me.cpu_time_ns > 0);
    assert!(me.power_w.is_none_or(|w| w >= 0.0));
    assert!(second.iter().all(|p| (0.0..=100.0).contains(&p.gpu_pct)));
  }
}
