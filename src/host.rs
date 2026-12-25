//! Host details for the web UI. Everything is best-effort: a field that
//! can't be read just comes back empty or zero and the page shows a dash.
//!
//! The figures are read fresh on every snapshot, but the sysinfo handles
//! they are read *through* are not rebuilt for it. Each snapshot sits on the
//! web UI's single-threaded runtime — every open event stream takes one
//! every two seconds — so time spent here is time the runtime can't answer
//! a request in. Building sysinfo's view of a thing costs far more than
//! re-reading it (walking `/sys/class/hwmon` to read one sensor), so each
//! of those views is kept process wide and only the one figure the page
//! shows is re-read. The disk figures need no view at all: one `statvfs` of
//! the workspace answers for the filesystem holding it.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use sysinfo::{Component, Components, CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

#[derive(Serialize)]
pub struct Host {
    pub hostname: String,
    /// The address the default route leaves from; empty when unroutable.
    pub ip: String,
    /// Busy time across all cores as a percentage, 0-100.
    pub cpu_usage: f32,
    /// Bytes.
    pub mem_total: u64,
    pub mem_available: u64,
    /// Degrees Celsius; None when no sensor is exposed.
    pub temp_c: Option<f32>,
    /// Bytes on the filesystem holding the workspace, where the clones and
    /// turn logs pile up. Both zero when it can't be measured.
    pub disk_total: u64,
    pub disk_available: u64,
    pub uptime_secs: u64,
}

/// `workspace` picks the filesystem the disk figures describe; everything
/// else is the host as a whole.
pub fn snapshot(workspace: &Path) -> Host {
    let (cpu_usage, mem_total, mem_available) = cpu_and_memory();
    let (disk_total, disk_available) = crate::disk::space(workspace).unwrap_or_default();
    Host {
        hostname: System::host_name().unwrap_or_default(),
        ip: local_ip(),
        cpu_usage,
        mem_total,
        mem_available,
        temp_c: cpu_temp(),
        disk_total,
        disk_available,
        uptime_secs: System::uptime().unwrap_or_default(),
    }
}

/// How long any of the sysinfo views below stands before it is built again,
/// so a sensor that appears or disappears is still noticed.
const LIST_TTL: Duration = Duration::from_secs(60);

/// The source address of a would-be packet to a public host; connecting a
/// UDP socket sends nothing but resolves the route.
fn local_ip() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| {
            socket.connect("1.1.1.1:80")?;
            socket.local_addr()
        })
        .map(|addr| addr.ip().to_string())
        .unwrap_or_default()
}

/// The System memory and CPU are read through, and the CPU figure it last
/// produced. Kept process wide rather than built per snapshot: constructing
/// one is itself a reading, and the usage figure is a diff against the
/// previous one, so every open event stream shares one measurement window
/// instead of racing the others for ever shorter, ever noisier deltas.
static SYSTEM: Mutex<Option<Sampled>> = Mutex::new(None);

struct Sampled {
    /// Carries the previous CPU reading sysinfo diffs the next refresh against.
    sys: System,
    at: Instant,
    usage: f32,
}

/// The shortest span a usage figure is measured over; below this it is
/// mostly quantization noise.
const CPU_WINDOW: Duration = Duration::from_millis(500);

/// Busy time as a percentage of all CPU time since the previous reading, and
/// total and available RAM in bytes.
fn cpu_and_memory() -> (f32, u64, u64) {
    let ram = MemoryRefreshKind::nothing().with_ram();
    let mut cached = crate::sync::lock(&SYSTEM);
    // The first call has no previous reading to diff against, so the figure
    // it gets is busy time since boot — the host's average rather than this
    // moment's, but a figure, and the next snapshot two seconds later
    // replaces it with a windowed one. Measuring a window here instead,
    // which is what sleeping through one amounted to, cost the web UI's
    // runtime half a second of the first page load.
    let sample = match &mut *cached {
        Some(sample) => {
            sample.sys.refresh_memory_specifics(ram);
            // Asked again within the window, the answer hasn't had time to
            // change, and re-diffing would only add noise.
            if sample.at.elapsed() >= CPU_WINDOW {
                sample.sys.refresh_cpu_usage();
                sample.at = Instant::now();
                sample.usage = sample.sys.global_cpu_usage();
            }
            sample
        }
        // A freshly built System carries its first reading already.
        none => {
            let Ok(sys) = System::new_with_specifics(
                RefreshKind::nothing()
                    .with_memory(ram)
                    .with_cpu(CpuRefreshKind::nothing().with_usage()),
            ) else {
                return (0.0, 0, 0);
            };
            none.insert(Sampled {
                usage: sys.global_cpu_usage(),
                at: Instant::now(),
                sys,
            })
        }
    };
    (
        sample.usage,
        sample.sys.total_memory(),
        sample.sys.available_memory(),
    )
}

/// A sysinfo listing kept across calls, and which one entry of it the page
/// is shown. Process wide like `SYSTEM`, and for the same reason: every open
/// event stream asks for the same one figure on its own tick, and both
/// halves of the work are wasted on repeat. Listing the sensors walks
/// `/sys/class/hwmon` and reads every one's name, label, and thresholds,
/// and reading them all out costs a file read each — some of them, an NVMe
/// drive's among them, served by the device rather than the kernel and slow
/// in proportion. Only the chosen entry is ever re-read, so a host with a
/// dozen drive sensors costs no more than one with none.
struct Listed<L> {
    list: L,
    /// Where in `list` the entry sits, settled when the list was built; None
    /// when nothing in it qualifies.
    chosen: Option<usize>,
    /// When the list itself was built, as opposed to re-read.
    listed: Instant,
}

/// The listing in `slot` and the index of its chosen entry, re-reading that
/// one entry in place while the list stands, and rebuilding the list —
/// which carries its first reading already — once it has stood `LIST_TTL`.
/// `build` is the listing and the pick made off it; None from it, or no
/// entry chosen, is None here.
fn chosen<L>(
    slot: &mut Option<Listed<L>>,
    build: impl FnOnce() -> Option<(L, Option<usize>)>,
    reread: impl FnOnce(&mut L, usize),
) -> Option<(&L, usize)> {
    match slot {
        Some(listed) if listed.listed.elapsed() < LIST_TTL => {
            if let Some(index) = listed.chosen {
                reread(&mut listed.list, index);
            }
        }
        _ => {
            let (list, chosen) = build()?;
            *slot = Some(Listed {
                list,
                chosen,
                listed: Instant::now(),
            });
        }
    }
    let listed = slot.as_ref()?;
    Some((&listed.list, listed.chosen?))
}

/// The host's sensors, and which of them speaks for the CPU.
static SENSORS: Mutex<Option<Listed<Components>>> = Mutex::new(None);

/// The CPU's temperature in degrees Celsius; None when the host exposes no
/// sensor to read it from.
fn cpu_temp() -> Option<f32> {
    let mut cached = crate::sync::lock(&SENSORS);
    let (components, index) = chosen(
        &mut cached,
        || {
            let components = Components::new_with_refreshed_list().ok()?;
            let chosen = choose_sensor(&components);
            Some((components, chosen))
        },
        |components, index| components[index].refresh(),
    )?;
    components[index].temperature()
}

/// Label fragments that mark a sensor as the CPU's, best first: a
/// package-wide reading (Intel's `Package id 0`, AMD's `Tctl`/`Tdie`) beats
/// a generic CPU or SoC zone, which beats one die or core of it.
/// `k10temp` and `zenpower` are AMD's drivers, whose labels never say "cpu".
const CPU_SENSOR_KEYS: &[&str] = &[
    "pkg", "package", "tctl", "tdie", "cpu", "soc", "k10temp", "zenpower", "core",
];

/// Which of the host's sensors speaks for the CPU: one labeled as such, else
/// any readable sensor at all, so a board that labels nothing still shows a
/// figure. Sensors with no temperature to give are skipped, since a chosen
/// one has to stay readable on every later tick.
///
/// The pick depends only on the labels, never on where a sensor sits in the
/// list: sysinfo gathers each device's sensors through a HashMap, so their
/// order differs from one listing to the next, and a first-match pick would
/// show a different sensor every time the list is rebuilt.
fn choose_sensor(components: &[Component]) -> Option<usize> {
    components
        .iter()
        .enumerate()
        .filter(|(_, component)| component.temperature().is_some())
        .min_by_key(|(_, component)| {
            let label = component.label().to_lowercase();
            let rank = CPU_SENSOR_KEYS
                .iter()
                .position(|key| label.contains(key))
                .unwrap_or(CPU_SENSOR_KEYS.len());
            (rank, component.label())
        })
        .map(|(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reading back one remembered sensor has to answer what scanning every
    /// sensor does, since the full scan is what the page was shown before.
    /// A host that exposes no sensor at all — a container with no
    /// `/sys/class/hwmon` — agrees trivially, on None.
    #[test]
    fn the_remembered_sensor_answers_like_a_full_scan() {
        let all = Components::new_with_refreshed_list().expect("sysinfo supports Linux");
        let scanned = choose_sensor(&all).map(|at| &all[at]);

        // Twice, so the second reading goes through the remembered list
        // rather than building one.
        assert_eq!(scanned.is_some(), cpu_temp().is_some());
        assert_eq!(scanned.is_some(), cpu_temp().is_some());
        // Both readings are live, and a busy host's CPU can move several
        // degrees between them, so the figures themselves aren't compared;
        // what must not differ is which sensor was read.
        let cached = crate::sync::lock(&SENSORS);
        let remembered = cached
            .as_ref()
            .and_then(|sensors| sensors.chosen.map(|at| &sensors.list[at]));
        assert_eq!(
            scanned.map(Component::label),
            remembered.map(Component::label),
            "the remembered sensor is not the one a full scan picks"
        );
    }
}
