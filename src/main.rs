// SPDX-License-Identifier: GPL-3.0-or-later
//! Kernel Pulse — read-only Linux telemetry.
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write, IsTerminal};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, thread};

type Counts = BTreeMap<String, u64>;
type Rates = BTreeMap<String, f64>;
type Result<T> = std::result::Result<T, String>;
const VERSION: &str = "1.0.0";
const CPU_FIELDS: [&str; 8] = ["user", "nice", "system", "idle", "iowait", "irq", "softirq", "steal"];
const VM_EVENTS: &[&str] = &[
    "pgfault", "pgmajfault", "pgpgin", "pgpgout", "pswpin", "pswpout",
    "oom_kill", "compact_stall", "compact_success", "compact_fail",
    "pgscan_kswapd", "pgscan_direct", "pgsteal_kswapd", "pgsteal_direct",
    "numa_hit", "numa_miss", "numa_pages_migrated",
];

#[derive(Debug, Default, Clone)]
struct Pressure {
    avg10: f64,
    avg60: f64,
    avg300: f64,
    total: u64,
}

#[derive(Default)]
struct Snapshot {
    cpus: BTreeMap<String, [u64; 8]>,
    counters: Counts,
    irq: Counts,
    softirq: Counts,
    memory: Counts,
    vm: Counts,
    pressure: BTreeMap<String, Pressure>,
    errors: BTreeMap<String, String>,
    load: Vec<f64>,
    uptime: Option<f64>,
    host: String,
    kernel: String,
    boot: Option<u64>,
}

#[derive(Default)]
struct Report {
    seconds: f64,
    timestamp: u64,
    cpu: Rates,
    detail: Rates,
    events: Rates,
    irq: Rates,
    softirq: Rates,
    vm: Rates,
    notes: Vec<String>,
}

fn integer(value: &str) -> Result<u64> {
    value.parse().map_err(|_| format!("invalid integer: {value}"))
}

fn finite(value: &str) -> Result<f64> {
    let n: f64 = value.parse().map_err(|_| format!("invalid number: {value}"))?;
    if n.is_finite() && n >= 0.0 {
        Ok(n)
    } else {
        Err("expected finite nonnegative number".into())
    }
}

fn read_source(root: &Path, name: &str) -> Result<String> {
    let file = File::open(root.join(name)).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() > 16 * 1024 * 1024 {
        return Err("source exceeds 16 MiB".into());
    }
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

fn parse_stat(text: &str) -> Result<(BTreeMap<String, [u64; 8]>, Counts, Option<u64>)> {
    let mut cpus = BTreeMap::new();
    let mut counters = Counts::new();
    let mut boot = None;
    for line in text.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let Some(key) = fields.first().copied() else { continue };
        if key == "cpu" || key.strip_prefix("cpu").map_or(false, |s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())) {
            if fields.len() < 9 {
                return Err(format!("short CPU row: {key}"));
            }
            let mut values = [0; 8];
            for (i, value) in values.iter_mut().enumerate() {
                *value = integer(fields[i + 1])?;
            }
            cpus.insert(key.into(), values);
        } else if ["intr", "ctxt", "processes", "procs_running", "procs_blocked", "softirq", "btime"].contains(&key) {
            let value = integer(fields.get(1).ok_or("missing stat value")?)?;
            if key == "btime" {
                boot = Some(value);
            } else {
                counters.insert(key.into(), value);
            }
        }
    }
    if !cpus.contains_key("cpu") {
        return Err("aggregate CPU missing".into());
    }
    Ok((cpus, counters, boot))
}

fn parse_interrupts(text: &str) -> Result<Counts> {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let columns = lines.next().unwrap_or("").split_whitespace().filter(|v| v.starts_with("CPU")).count();
    if columns == 0 {
        return Err("missing CPU header".into());
    }
    let mut result = Counts::new();
    for line in lines {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() <= columns || !fields[0].ends_with(':') {
            continue;
        }
        let values = fields[1..=columns].iter().map(|v| integer(v)).collect::<Result<Vec<_>>>();
        if let Ok(values) = values {
            let sum = values.iter().try_fold(0u64, |a, b| a.checked_add(*b)).ok_or("interrupt overflow")?;
            result.insert(fields[0].trim_end_matches(':').into(), sum);
        }
    }
    if result.is_empty() {
        return Err("no readable interrupt counters".into());
    }
    Ok(result)
}

fn parse_pressure(text: &str, resource: &str) -> Result<BTreeMap<String, Pressure>> {
    let mut result = BTreeMap::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let kind = fields.next().unwrap_or("");
        if kind != "some" && kind != "full" { continue; }
        let values: BTreeMap<_, _> = fields.filter_map(|v| v.split_once('=')).collect();
        let get = |key| values.get(key).copied().ok_or_else(|| format!("missing PSI {key}"));
        let p = Pressure {
            avg10: finite(get("avg10")?)?,
            avg60: finite(get("avg60")?)?,
            avg300: finite(get("avg300")?)?,
            total: integer(get("total")?)?,
        };
        if [p.avg10, p.avg60, p.avg300].iter().any(|v| *v > 100.0) {
            return Err("PSI exceeds 100 percent".into());
        }
        result.insert(format!("{resource}_{kind}"), p);
    }
    if result.is_empty() { return Err("no PSI rows".into()); }
    Ok(result)
}

fn parse_memory(text: &str) -> Result<Counts> {
    let mut result = Counts::new();
    for line in text.lines() {
        let f: Vec<_> = line.split_whitespace().collect();
        if f.len() == 3 && f[2] == "kB" {
            let bytes = integer(f[1])?.checked_mul(1024).ok_or("memory overflow")?;
            result.insert(f[0].trim_end_matches(':').into(), bytes);
        }
    }
    if result.get("MemTotal").copied().unwrap_or(0) == 0 { return Err("MemTotal missing".into()); }
    Ok(result)
}

fn parse_vm(text: &str) -> Result<Counts> {
    let mut result = Counts::new();
    for line in text.lines() {
        let f: Vec<_> = line.split_whitespace().collect();
        if let Some(key) = f.first() {
            if VM_EVENTS.contains(key) {
                if f.len() != 2 { return Err("invalid VM row".into()); }
                result.insert((*key).into(), integer(f[1])?);
            }
        }
    }
    if result.is_empty() { return Err("no VM counters".into()); }
    Ok(result)
}

fn parse_load(text: &str) -> Result<Vec<f64>> {
    let values = text.split_whitespace().take(3).map(finite).collect::<Result<Vec<_>>>()?;
    if values.len() != 3 { return Err("short loadavg".into()); }
    Ok(values)
}

fn collect(root: &Path) -> Snapshot {
    let mut s = Snapshot::default();
    macro_rules! source {
        ($name:expr, $parser:expr, $apply:expr) => {
            match read_source(root, $name).and_then($parser) {
                Ok(value) => ($apply)(value),
                Err(error) => { s.errors.insert($name.into(), error); }
            }
        };
    }
    source!("stat", |t: String| parse_stat(&t), |(cpus, counters, boot)| { s.cpus = cpus; s.counters = counters; s.boot = boot; });
    source!("interrupts", |t: String| parse_interrupts(&t), |v| s.irq = v);
    source!("softirqs", |t: String| parse_interrupts(&t), |v| s.softirq = v);
    source!("meminfo", |t: String| parse_memory(&t), |v| s.memory = v);
    source!("vmstat", |t: String| parse_vm(&t), |v| s.vm = v);
    source!("loadavg", |t: String| parse_load(&t), |v| s.load = v);
    source!("uptime", |t: String| finite(t.split_whitespace().next().unwrap_or("")), |v| s.uptime = Some(v));
    source!("sys/kernel/hostname", |t: String| Ok::<String, String>(t.trim().to_owned()), |v| s.host = v);
    source!("sys/kernel/osrelease", |t: String| Ok::<String, String>(t.trim().to_owned()), |v| s.kernel = v);
    for resource in ["cpu", "memory", "io"] {
        let name = format!("pressure/{resource}");
        match read_source(root, &name).and_then(|t: String| parse_pressure(&t, resource)) {
            Ok(v) => s.pressure.extend(v),
            Err(e) => { s.errors.insert(name, e); }
        }
    }
    s
}

fn cpu_detail(a: &[u64; 8], b: &[u64; 8]) -> Option<Rates> {
    let mut delta = [0.0; 8];
    for i in 0..8 { delta[i] = b[i].checked_sub(a[i])? as f64; }
    let total: f64 = delta.iter().sum();
    if total == 0.0 { return None; }
    Some(CPU_FIELDS.iter().zip(delta).map(|(k, v)| (k.to_string(), 100.0 * v / total)).collect())
}

fn rates(a: &Counts, b: &Counts, seconds: f64, notes: &mut Vec<String>) -> Rates {
    let mut result = Rates::new();
    for (key, value) in b {
        if let Some(delta) = a.get(key).and_then(|old| value.checked_sub(*old)) {
            result.insert(key.clone(), delta as f64 / seconds);
        } else { notes.push(format!("counter unavailable or reset: {key}")); }
    }
    result
}

fn compare(a: &Snapshot, b: &Snapshot, seconds: f64) -> Report {
    let mut r = Report { seconds, timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(), ..Report::default() };
    if seconds <= 0.0 || a.boot != b.boot {
        r.notes.push("invalid interval or boot changed".into());
        return r;
    }
    for (key, current) in &b.cpus {
        if let Some(detail) = a.cpus.get(key).and_then(|old| cpu_detail(old, current)) {
            r.cpu.insert(key.clone(), (100.0 - detail["idle"] - detail["iowait"]).clamp(0.0, 100.0));
            if key == "cpu" { r.detail = detail; }
        }
    }
    r.events = rates(&a.counters, &b.counters, seconds, &mut r.notes);
    r.events.remove("procs_running");
    r.events.remove("procs_blocked");
    r.irq = rates(&a.irq, &b.irq, seconds, &mut r.notes);
    r.softirq = rates(&a.softirq, &b.softirq, seconds, &mut r.notes);
    r.vm = rates(&a.vm, &b.vm, seconds, &mut r.notes);
    r
}

fn used(m: &Counts, total: &str, free: &str) -> Option<f64> {
    let t = *m.get(total)?;
    let f = *m.get(free)?;
    if t == 0 || f > t { return None; }
    Some(100.0 * (t - f) as f64 / t as f64)
}

fn safe(text: &str) -> String {
    text.chars().map(|c| if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') { ' ' } else { c }).collect()
}

fn paint(text: &str, color: &str, enabled: bool) -> String {
    if enabled { format!("\x1b[38;5;{color}m{text}\x1b[0m") } else { text.into() }
}

fn bar(value: f64, width: usize) -> String {
    let n = (value.clamp(0.0, 100.0) * width as f64 / 100.0).round() as usize;
    format!("{}{}", "█".repeat(n), "░".repeat(width - n))
}

fn section(title: &str, color: bool) {
    println!("\n{}", paint(&format!("◆ {title} {}", "─".repeat(32)), "117", color));
}

fn meter(name: &str, value: f64, color: bool) {
    let hue = if value >= 90.0 { "203" } else if value >= 70.0 { "221" } else { "117" };
    println!("  {:<18} {} {:>6.1}%", safe(name), paint(&bar(value, 30), hue, color), value);
}

fn ranked(title: &str, values: &Rates, color: bool) {
    section(title, color);
    let mut rows: Vec<_> = values.iter().collect();
    rows.sort_by(|a, b| b.1.total_cmp(a.1).then(a.0.cmp(b.0)));
    let max = rows.first().map_or(0.0, |r| *r.1);
    for (name, value) in rows.into_iter().take(12) {
        let relative = if max > 0.0 { 100.0 * value / max } else { 0.0 };
        println!("  {:<22} {} {:>12.2}/s", safe(name), paint(&bar(relative, 24), "183", color), value);
    }
    if values.is_empty() { println!("  unavailable"); }
}

fn sparkline(history: &VecDeque<f64>) -> String {
    let symbols = ['▁','▂','▃','▄','▅','▆','▇','█'];
    history.iter().map(|v| symbols[(v.clamp(0.0, 100.0) * 7.0 / 100.0).round() as usize]).collect()
}

fn dashboard(s: &Snapshot, r: &Report, history: &VecDeque<f64>, color: bool) {
    println!("{}", paint("╔════════════════════════════════════════════════════════════╗\n║       ◉  K E R N E L   P U L S E  /  R U S T              ║\n║                L U N A R   O B S E R V A T O R Y          ║\n╚════════════════════════════════════════════════════════════╝", "117", color));
    println!("  {} · {} · {} · v{}", safe(&s.host), safe(&s.kernel), env::consts::ARCH, VERSION);
    println!("  Sampling window: {:.3}s", r.seconds);
    section("PROCESSOR / SCHEDULER", color);
    for (key, value) in &r.cpu { meter(key, *value, color); }
    println!("  History  {}", paint(&sparkline(history), "183", color));
    if !history.is_empty() {
        let mean = history.iter().sum::<f64>() / history.len() as f64;
        println!("  min {:.1}% · mean {:.1}% · max {:.1}%", history.iter().copied().fold(f64::INFINITY, f64::min), mean, history.iter().copied().fold(0.0, f64::max));
    }
    for (k,v) in &r.events { println!("  {:<22} {:>12.2}/s", k, v); }
    for k in ["procs_running", "procs_blocked"] { if let Some(v) = s.counters.get(k) { println!("  {k:<22} {v:>12}"); } }
    println!("  Load averages: {:?}", s.load);
    section("CPU TIME DISTRIBUTION", color);
    for (key, value) in &r.detail { meter(key, *value, color); }
    section("MEMORY / SWAP", color);
    if let Some(v) = used(&s.memory, "MemTotal", "MemAvailable") { meter("Memory", v, color); }
    if let Some(v) = used(&s.memory, "SwapTotal", "SwapFree") { meter("Swap", v, color); }
    for k in ["MemTotal", "MemAvailable", "Cached", "Slab", "Dirty", "SwapTotal", "SwapFree"] { if let Some(v) = s.memory.get(k) { println!("  {k:<22} {:>10.2} MiB", *v as f64 / 1048576.0); } }
    section("PRESSURE STALL INFORMATION", color);
    for (key, p) in &s.pressure { meter(key, p.avg10, color); println!("    avg60 {:.2}% · avg300 {:.2}% · total {} µs", p.avg60, p.avg300, p.total); }
    ranked("SOFTIRQ CONSTELLATION", &r.softirq, color);
    ranked("HARDWARE INTERRUPTS", &r.irq, color);
    ranked("VIRTUAL MEMORY EVENTS", &r.vm, color);
    section("COLLECTION STATUS", color);
    for (k,v) in &s.errors { println!("  {}: {}", safe(k), safe(v)); }
    for note in &r.notes { println!("  {}", safe(note)); }
    println!("  {}", paint("◉ READ ONLY · PROCFS · PSI · CTRL-C TO EXIT", "114", color));
}

// JSON encoding is intentionally dependency-free. All external strings are escaped.
fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < '\u{20}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
fn object(items: impl IntoIterator<Item=(String,String)>) -> String {
    format!("{{{}}}", items.into_iter().map(|(k,v)| format!("{}:{v}", quote(&k))).collect::<Vec<_>>().join(","))
}
fn numeric_map<T: std::fmt::Display>(map: &BTreeMap<String,T>) -> String {
    object(map.iter().map(|(k,v)| (k.clone(), v.to_string())))
}
fn json(s: &Snapshot, r: &Report) -> String {
    let pressure = object(s.pressure.iter().map(|(k,p)| (k.clone(), format!("{{\"avg10\":{},\"avg60\":{},\"avg300\":{},\"total_us\":{}}}", p.avg10,p.avg60,p.avg300,p.total))));
    let errors = object(s.errors.iter().map(|(k,v)| (k.clone(),quote(v))));
    let notes = format!("[{}]", r.notes.iter().map(|v| quote(v)).collect::<Vec<_>>().join(","));
    object([
        ("timestamp_unix".into(), r.timestamp.to_string()),
        ("seconds".into(), r.seconds.to_string()),
        ("hostname".into(), quote(&s.host)),
        ("kernel".into(), quote(&s.kernel)),
        ("architecture".into(), quote(env::consts::ARCH)),
        ("cpu_busy_percent".into(), numeric_map(&r.cpu)),
        ("cpu_detail".into(), numeric_map(&r.detail)),
        ("rates_per_second".into(), numeric_map(&r.events)),
        ("irq_per_second".into(), numeric_map(&r.irq)),
        ("softirq_per_second".into(), numeric_map(&r.softirq)),
        ("vm_rates_per_second".into(), numeric_map(&r.vm)),
        ("memory_bytes".into(), numeric_map(&s.memory)),
        ("counters".into(), numeric_map(&s.counters)),
        ("pressure".into(), pressure),
        ("load_average".into(), format!("{:?}", s.load)),
        ("uptime_seconds".into(), s.uptime.map_or("null".into(), |v| v.to_string())),
        ("errors".into(), errors),
        ("notes".into(), notes),
    ])
}
fn metric<T: std::fmt::Display>(name: &str, label: &str, values: &BTreeMap<String,T>) {
    for (k,v) in values { println!("kernel_pulse_{name}{{{label}={}}} {v}", quote(k)); }
}
fn prometheus(s: &Snapshot, r: &Report) {
    metric("cpu_busy_percent", "cpu", &r.cpu);
    metric("cpu_time_percent", "kind", &r.detail);
    metric("event_rate", "event", &r.events);
    metric("irq_rate", "irq", &r.irq);
    metric("softirq_rate", "type", &r.softirq);
    metric("vm_event_rate", "event", &r.vm);
    metric("memory_bytes", "kind", &s.memory);
    for (k,p) in &s.pressure {
        for (window,value) in [(10,p.avg10),(60,p.avg60),(300,p.avg300)] { println!("kernel_pulse_pressure_percent{{kind={},window=\"{window}\"}} {value}",quote(k)); }
        println!("kernel_pulse_pressure_stall_seconds_total{{kind={}}} {}",quote(k),p.total as f64 / 1e6);
    }
    for (i,v) in s.load.iter().enumerate() { println!("kernel_pulse_load_average{{minutes=\"{}\"}} {v}",[1,5,15][i]); }
    if let Some(v) = s.uptime { println!("kernel_pulse_uptime_seconds {v}"); }
    for (name,total,free) in [("memory","MemTotal","MemAvailable"),("swap","SwapTotal","SwapFree")] { if let Some(v) = used(&s.memory,total,free) { println!("kernel_pulse_{name}_used_percent {v}"); } }
    for k in ["procs_running","procs_blocked"] { if let Some(v) = s.counters.get(k) { println!("kernel_pulse_processes{{state={}}} {v}",quote(k)); } }
    println!("kernel_pulse_collection_errors {}",s.errors.len());
}

fn interval(text: &str) -> Result<Duration> {
    let (number, factor) = if let Some(v) = text.strip_suffix("ms") { (v,0.001) } else if let Some(v) = text.strip_suffix('s') { (v,1.0) } else { return Err("interval requires ms or s suffix".into()); };
    let seconds = finite(number)? * factor;
    if !(0.1..=3600.0).contains(&seconds) { return Err("interval must be 100ms–3600s".into()); }
    Ok(Duration::from_secs_f64(seconds))
}
fn run() -> Result<()> {
    let mut root = PathBuf::from("/proc");
    let mut delay = Duration::from_secs(1);
    let mut watch = false;
    let mut color = io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none();
    let mut format = String::from("terminal");
    let mut doctor = false;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--watch" => watch = true,
            "--no-color" => color = false,
            "--doctor" => doctor = true,
            "--proc" => root = PathBuf::from(args.next().ok_or("missing proc path")?),
            "--interval" => delay = interval(&args.next().ok_or("missing interval")?)?,
            "--format" => format = args.next().ok_or("missing format")?,
            "--version" => { println!("{VERSION}"); return Ok(()); }
            "--help" | "-h" => { println!("Kernel Pulse Rust {VERSION}\n--watch --interval 1s --format terminal|json|prometheus\n--proc PATH --no-color --doctor --version\nRun cargo test for regression tests."); return Ok(()); }
            _ => return Err(format!("unknown argument: {arg}")),
        }
    }
    if !["terminal","json","prometheus"].contains(&format.as_str()) { return Err("invalid format".into()); }
    if watch && format == "prometheus" { return Err("Prometheus requires a single sample".into()); }
    let mut a = collect(&root);
    if doctor { println!("{}", json(&a,&Report::default())); return Ok(()); }
    if a.cpus.is_empty() { return Err("aggregate CPU unavailable".into()); }
    let mut previous = Instant::now();
    let mut history = VecDeque::new();
    loop {
        thread::sleep(delay);
        let b = collect(&root);
        if b.cpus.is_empty() { return Err("aggregate CPU unavailable".into()); }
        let now = Instant::now();
        let r = compare(&a,&b,now.duration_since(previous).as_secs_f64());
        if let Some(v) = r.cpu.get("cpu") { if history.len() == 60 { history.pop_front(); } history.push_back(*v); }
        match format.as_str() {
            "json" => println!("{}",json(&b,&r)),
            "prometheus" => prometheus(&b,&r),
            _ => { if watch && io::stdout().is_terminal() { print!("\x1b[2J\x1b[H"); } dashboard(&b,&r,&history,color); }
        }
        io::stdout().flush().map_err(|e| e.to_string())?;
        if !watch { break; }
        a = b;
        previous = now;
    }
    Ok(())
}
fn main() {
    if let Err(e) = run() { eprintln!("kernel-pulse: {}",safe(&e)); std::process::exit(1); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_guest_not_double_counted() {
        let (cpus, _, _) = parse_stat("cpu 1 2 3 4 5 6 7 8 9 10").unwrap();
        assert_eq!(cpus["cpu"], [1,2,3,4,5,6,7,8]);
    }

    #[test]
    fn cpu_reset() {
        assert!(cpu_detail(&[1;8], &[0;8]).is_none());
    }

    #[test]
    fn cpu_no_ticks() {
        assert!(cpu_detail(&[0;8], &[0;8]).is_none());
    }

    #[test]
    fn cpu_distribution() {
        let d = cpu_detail(&[0;8], &[25,0,0,75,0,0,0,0]).unwrap();
        assert_eq!(d["user"], 25.0);
    }

    #[test]
    fn irq_description_ignored() {
        let m = parse_interrupts("CPU0 CPU1\n4: 2 3 device 99").unwrap();
        assert_eq!(m["4"], 5);
    }

    #[test]
    fn irq_missing_header() {
        assert!(parse_interrupts("").is_err());
    }

    #[test]
    fn pressure_valid() {
        let p = parse_pressure("some avg10=1 avg60=2 avg300=3 total=42", "cpu").unwrap();
        assert_eq!(p["cpu_some"].total, 42);
    }

    #[test]
    fn pressure_nan() {
        assert!(parse_pressure("some avg10=NaN avg60=2 avg300=3 total=42", "cpu").is_err());
    }

    #[test]
    fn pressure_missing() {
        assert!(parse_pressure("some avg10=1", "cpu").is_err());
    }

    #[test]
    fn memory_units() {
        let m = parse_memory("MemTotal: 42 kB\nHugePages_Total: 1").unwrap();
        assert_eq!(m["MemTotal"], 43008);
        assert!(!m.contains_key("HugePages_Total"));
    }

    #[test]
    fn memory_overflow() {
        assert!(parse_memory("MemTotal: 18446744073709551615 kB").is_err());
    }

    #[test]
    fn vm_gauge_excluded() {
        let m = parse_vm("pgfault 42\nnr_free_pages 99").unwrap();
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn rate_reset() {
        let a = Counts::from([("x".into(), 10)]);
        let b = Counts::from([("x".into(), 9)]);
        assert!(rates(&a,&b,1.0,&mut Vec::new()).is_empty());
    }

    #[test]
    fn rate_valid() {
        let a = Counts::from([("x".into(), 10)]);
        let b = Counts::from([("x".into(), 30)]);
        assert_eq!(rates(&a,&b,2.0,&mut Vec::new())["x"], 10.0);
    }

    #[test]
    fn boot_change() {
        let a = Snapshot { boot: Some(1), ..Snapshot::default() };
        let b = Snapshot { boot: Some(2), ..Snapshot::default() };
        assert!(!compare(&a,&b,1.0).notes.is_empty());
    }

    #[test]
    fn zero_swap() {
        let m = Counts::from([("SwapTotal".into(),0),("SwapFree".into(),0)]);
        assert!(used(&m,"SwapTotal","SwapFree").is_none());
    }

    #[test]
    fn json_escape() {
        assert_eq!(quote("a\n\"\\"), "\"a\\n\\\"\\\\\"");
    }

    #[test]
    fn interval_bounds() {
        assert!(interval("99ms").is_err());
        assert_eq!(interval("250ms").unwrap(), Duration::from_millis(250));
    }

    #[test]
    fn load_short() {
        assert!(parse_load("1 2").is_err());
    }

    #[test]
    fn terminal_escape() {
        assert_eq!(safe("a\x1bb"), "a b");
    }

    #[test]
    fn meter_width() {
        assert_eq!(bar(50.0, 10).chars().count(), 10);
    }
}
