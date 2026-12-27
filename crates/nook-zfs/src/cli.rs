use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::{
    CreatePool, Error, Importable, LOCKED, Point, Pool, PoolStatus, PropValue, Result, Scan,
    Snapshot, Token, Zfs, parse_importable, parse_scan, parse_status,
};

#[derive(Debug)]
pub struct Output {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs external programs; swapped out in tests.
pub trait Runner: Send + Sync {
    /// Run `program` and wait at most `timeout`, failing with
    /// [`io::ErrorKind::TimedOut`] after killing it. `input` is all it can read.
    fn run_with(
        &self,
        program: &str,
        args: &[String],
        input: &[u8],
        timeout: Duration,
    ) -> io::Result<Output>;

    fn run(&self, program: &str, args: &[String], timeout: Duration) -> io::Result<Output> {
        self.run_with(program, args, &[], timeout)
    }

    /// Run `program` for as long as it takes, copying what it prints to `out`.
    /// It is killed if `out` fails.
    fn read_from(&self, program: &str, args: &[String], out: &mut dyn Write) -> io::Result<Output> {
        let _ = (program, args, out);
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Run `program` for as long as it takes, feeding it `input`. If that fails
    /// the program sees its input end.
    fn write_to(&self, program: &str, args: &[String], input: &mut dyn Read) -> io::Result<Output> {
        let _ = (program, args, input);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// How much of a stream is copied at once.
const CHUNK: usize = 128 << 10;

fn copy(from: &mut dyn Read, to: &mut dyn Write) -> io::Result<()> {
    let mut buf = vec![0; CHUNK];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => to.write_all(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn read_all(mut r: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = r.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run_with(
        &self,
        program: &str,
        args: &[String],
        input: &[u8],
        timeout: Duration,
    ) -> io::Result<Output> {
        // The parsers match English output.
        let mut child = Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(if input.is_empty() {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            // One that ends without reading it says why itself.
            let _ = stdin.write_all(input);
        }
        let stdout = read_all(child.stdout.take().expect("piped"));
        let stderr = read_all(child.stderr.take().expect("piped"));

        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                // A process stuck in the kernel can't die until its call returns;
                // reap it in the background rather than wait here.
                std::thread::spawn(move || child.wait());
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out after {}s", timeout.as_secs_f64()),
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        Ok(Output {
            code: status.code(),
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        })
    }

    fn read_from(&self, program: &str, args: &[String], out: &mut dyn Write) -> io::Result<Output> {
        let mut child = Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = read_all(child.stderr.take().expect("piped"));
        let copied = copy(child.stdout.as_mut().expect("piped"), out);
        if copied.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        copied?;
        Ok(Output {
            code: status.code(),
            stdout: String::new(),
            stderr: stderr.join().unwrap_or_default(),
        })
    }

    fn write_to(&self, program: &str, args: &[String], input: &mut dyn Read) -> io::Result<Output> {
        let mut child = Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = read_all(child.stdout.take().expect("piped"));
        let stderr = read_all(child.stderr.take().expect("piped"));
        let mut stdin = child.stdin.take().expect("piped");
        // Whatever went wrong, what it made of its input is the answer.
        let _ = copy(input, &mut stdin);
        drop(stdin);
        Ok(Output {
            code: child.wait()?.code(),
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        })
    }
}

/// Default limit for commands that only read state.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
/// Default limit for commands that change pools or datasets.
pub const CHANGE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Copy)]
enum Kind {
    Query,
    Change,
}

/// Drives the `zpool` and `zfs` command-line tools with script-friendly flags.
pub struct CliZfs<R: Runner = SystemRunner> {
    runner: R,
    zpool: String,
    zfs: String,
    search_dirs: Vec<PathBuf>,
    query_timeout: Duration,
    change_timeout: Duration,
}

impl CliZfs<SystemRunner> {
    pub fn system() -> Self {
        Self::new(SystemRunner)
    }
}

impl<R: Runner> CliZfs<R> {
    pub fn new(runner: R) -> Self {
        Self {
            runner,
            zpool: "zpool".into(),
            zfs: "zfs".into(),
            search_dirs: Vec::new(),
            query_timeout: QUERY_TIMEOUT,
            change_timeout: CHANGE_TIMEOUT,
        }
    }

    /// How long a command may run: `query` for reads, `change` for writes.
    pub fn with_timeouts(mut self, query: Duration, change: Duration) -> Self {
        self.query_timeout = query;
        self.change_timeout = change;
        self
    }

    pub fn with_binaries(mut self, zpool: impl Into<String>, zfs: impl Into<String>) -> Self {
        self.zpool = zpool.into();
        self.zfs = zfs.into();
        self
    }

    /// Directories `zpool import` searches for devices (`-d`), instead of the default.
    pub fn with_search_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.search_dirs = dirs;
        self
    }

    fn run(&self, program: &str, args: &[String], input: &[u8], kind: Kind) -> Result<Output> {
        let timeout = match kind {
            Kind::Query => self.query_timeout,
            Kind::Change => self.change_timeout,
        };
        self.runner
            .run_with(program, args, input, timeout)
            .map_err(|e| match e.kind() {
                io::ErrorKind::TimedOut => Error::Timeout {
                    cmd: format!("{program} {}", args.join(" ")),
                    after: timeout,
                    changing: matches!(kind, Kind::Change),
                },
                _ => Error::Io(e),
            })
    }

    fn exec(&self, program: &str, args: Vec<String>, kind: Kind) -> Result<Output> {
        self.exec_with(program, args, &[], kind)
    }

    fn exec_with(
        &self,
        program: &str,
        args: Vec<String>,
        input: &[u8],
        kind: Kind,
    ) -> Result<Output> {
        let cmd = format!("{program} {}", args.join(" "));
        let out = self.run(program, &args, input, kind)?;
        if out.code != Some(0) {
            return Err(failed(cmd, out));
        }
        Ok(out)
    }

    fn send_to(&self, args: &[&str], out: &mut dyn Write) -> Result<()> {
        let args: Vec<String> = args.iter().map(|a| s(a)).collect();
        let o = self.runner.read_from(&self.zfs, &args, out)?;
        match o.code {
            Some(0) => Ok(()),
            _ => Err(failed(format!("{} {}", self.zfs, args.join(" ")), o)),
        }
    }

    fn zpool(&self, kind: Kind, args: Vec<String>) -> Result<String> {
        self.exec(&self.zpool, args, kind).map(|o| o.stdout)
    }

    /// `zpool status` with its devices named as `flag` says.
    fn status(&self, pool: &str, flag: &str) -> Result<PoolStatus> {
        let out = self.zpool(Kind::Query, vec![s("status"), s(flag), s("-p"), s(pool)])?;
        parse_status(&out).map_err(|e| parse_err("zpool status", e))
    }

    /// The GUID of the device that `by_path`, the pool's status, calls `name`:
    /// changes don't accept the partition paths `status -P` prints for whole disks.
    fn device_guid(&self, by_path: &PoolStatus, pool: &str, name: &str) -> Result<String> {
        // The same tree, named by GUID.
        let by_guid = self.status(pool, "-g")?;
        let (paths, guids) = (by_path.device_paths(), by_guid.device_paths());
        paths
            .iter()
            .position(|p| *p == name)
            .filter(|_| paths.len() == guids.len())
            .map(|i| s(guids[i]))
            .filter(|g| g.parse::<u64>().is_ok())
            .ok_or_else(|| Error::NotFound(format!("{name} is not in pool {pool}")))
    }

    fn zfs(&self, kind: Kind, args: Vec<String>) -> Result<String> {
        self.exec(&self.zfs, args, kind).map(|o| o.stdout)
    }

    fn search_args(&self) -> Vec<String> {
        self.search_dirs
            .iter()
            .flat_map(|d| ["-d".to_string(), d.display().to_string()])
            .collect()
    }

    fn import_pool(&self, force: bool, guid: u64, read_only: bool) -> Result<()> {
        // -N: datasets of a pool from elsewhere could mount over host paths.
        let mut args = vec![s("import"), s("-N")];
        if force {
            args.push(s("-f"));
        }
        args.extend(self.search_args());
        if read_only {
            args.extend([s("-o"), s("readonly=on")]);
        }
        args.push(guid.to_string());
        self.zpool(Kind::Change, args).map(drop)
    }

    /// Without `-s`, zfs sorts snapshots by dataset and then by age.
    fn list_snapshots(&self, which: &[&str]) -> Result<Vec<Snapshot>> {
        let columns = "name,creation,used,referenced";
        let args = ["list", "-H", "-p", "-t", "snapshot", "-o", columns];
        let out = self.zfs(
            Kind::Query,
            args.iter().chain(which).map(|a| s(a)).collect(),
        )?;
        out.lines()
            .filter(|l| !l.is_empty())
            .map(|l| {
                let bad = || parse_err("zfs list -t snapshot", format!("bad line {l:?}"));
                let num = |v: &str| v.parse::<u64>().map_err(|_| bad());
                let [name, created, used, referenced] = l.split('\t').collect::<Vec<_>>()[..]
                else {
                    return Err(bad());
                };
                Ok(Snapshot {
                    name: name.into(),
                    created: num(created)?,
                    used: num(used)?,
                    referenced: num(referenced)?,
                })
            })
            .collect()
    }

    /// Sorted by mountpoint, so parents come before their children.
    fn filesystems(&self, pool: &str) -> Result<Vec<Filesystem>> {
        let columns = "name,mountpoint,canmount,mounted,keystatus";
        let out = self.zfs(
            Kind::Query,
            [
                "list",
                "-H",
                "-o",
                columns,
                "-t",
                "filesystem",
                "-s",
                "mountpoint",
                "-r",
                pool,
            ]
            .map(s)
            .into(),
        )?;
        out.lines()
            .map(|line| {
                let [name, mountpoint, canmount, mounted, keystatus] =
                    line.split('\t').collect::<Vec<_>>()[..]
                else {
                    return Err(parse_err("zfs list", line));
                };
                Ok(Filesystem {
                    name: name.into(),
                    mountpoint: mountpoint.into(),
                    wanted: canmount == "on" && mounted == "no" && mountpoint.starts_with('/'),
                    locked: keystatus == "unavailable",
                })
            })
            .collect()
    }
}

struct Filesystem {
    name: String,
    mountpoint: PathBuf,
    /// It should be mounted and isn't.
    wanted: bool,
    locked: bool,
}

impl Filesystem {
    /// Why its mountpoint isn't a place under `/<pool>`, if it isn't. A pool from
    /// elsewhere can ask for any path, such as `/`, or lead there with a link.
    fn outside(&self, pool: &str) -> Option<String> {
        let at = &self.mountpoint;
        if !at.starts_with(Path::new("/").join(pool))
            || at.components().any(|c| c == Component::ParentDir)
        {
            return Some(format!("it mounts at {}", at.display()));
        }
        let (dir, real) = at
            .ancestors()
            .filter(|dir| dir.parent().is_some())
            .find_map(|dir| Some((dir, dir.canonicalize().ok()?)))?;
        (dir != real).then(|| format!("{} is a link to {}", dir.display(), real.display()))
    }
}

fn failed(cmd: String, out: Output) -> Error {
    Error::Command {
        cmd,
        code: out.code,
        stderr: out.stderr.trim().to_string(),
    }
}

/// The properties of every copy.
const COPY: [&str; 2] = ["readonly=on", "canmount=noauto"];
const COPY_OF_VOLUME: [&str; 2] = ["readonly=on", "volmode=none"];

/// What `zfs send -nvt` prints of a token. The token is the other host's to
/// make up, so anything unknown in it, or there twice, is refused.
fn parse_token(out: &str) -> std::result::Result<Token, String> {
    const FLAGS: [&str; 4] = ["embedok", "compressok", "largeblockok", "rawok"];
    const NUMBERS: [&str; 5] = ["object", "offset", "bytes", "toguid", "fromguid"];
    let mut lines = out.lines();
    if lines.next() != Some("resume token contents:") {
        return Err("no contents".into());
    }
    let mut name = None;
    let mut numbers = BTreeMap::new();
    for line in lines {
        if line.is_empty() || line.starts_with("nvlist version: ") {
            continue;
        }
        // What follows the contents is about the send, such as its size.
        let Some((key, value)) = line.strip_prefix('\t').and_then(|l| l.split_once(" = ")) else {
            break;
        };
        let again = match key {
            "toname" => name.replace(value.to_string()).is_some(),
            k if NUMBERS.contains(&k) => {
                let n = value.strip_prefix("0x").unwrap_or_default();
                let n = u64::from_str_radix(n, 16).map_err(|_| format!("bad {key}"))?;
                numbers.insert(key, n).is_some()
            }
            k if FLAGS.contains(&k) => false,
            _ => return Err(format!("{key:?} isn't expected")),
        };
        if again {
            return Err(format!("{key} is there twice"));
        }
    }
    let snapshot = name.ok_or("no toname")?;
    crate::one_snapshot(&snapshot).map_err(|e| e.to_string())?;
    Ok(Token {
        snapshot,
        guid: *numbers.get("toguid").ok_or("no toguid")?,
        from_guid: numbers.get("fromguid").copied().unwrap_or(0),
    })
}

fn s(v: &str) -> String {
    v.to_string()
}

fn parse_err(cmd: &str, detail: impl Into<String>) -> Error {
    Error::Parse {
        cmd: cmd.into(),
        detail: detail.into(),
    }
}

fn kv_args(flag: &str, props: &BTreeMap<String, String>) -> Vec<String> {
    props
        .iter()
        .flat_map(|(k, v)| [s(flag), format!("{k}={v}")])
        .collect()
}

/// Whether a device in an import listing is a ZFS volume.
fn is_volume(device: &str) -> bool {
    let name = device.strip_prefix("/dev/").unwrap_or(device);
    let number = name.strip_prefix("zd").unwrap_or_default();
    name.starts_with("zvol/") || number.starts_with(|c: char| c.is_ascii_digit())
}

impl<R: Runner> Zfs for CliZfs<R> {
    fn pools(&self) -> Result<Vec<Pool>> {
        let list = self.zpool(
            Kind::Query,
            vec![
                s("list"),
                s("-H"),
                s("-p"),
                s("-o"),
                s("name,guid,health,size,allocated,free,readonly"),
            ],
        )?;
        let mut pools = Vec::new();
        for line in list.lines().filter(|l| !l.trim().is_empty()) {
            let f: Vec<&str> = line.split('\t').collect();
            let [name, guid, health, size, alloc, free, ro] = f[..] else {
                return Err(parse_err("zpool list", format!("bad row {line:?}")));
            };
            let num = |v: &str| {
                v.parse::<u64>()
                    .map_err(|_| parse_err("zpool list", format!("bad number {v:?}")))
            };
            let status = self.status(name, "-P")?;
            pools.push(Pool {
                name: name.into(),
                guid: num(guid)?,
                health: health.into(),
                size: num(size)?,
                allocated: num(alloc)?,
                free: num(free)?,
                read_only: ro == "on",
                status,
            });
        }
        Ok(pools)
    }

    fn importable(&self) -> Result<Vec<Importable>> {
        let mut args = vec![s("import")];
        args.extend(self.search_args());
        let out = self.run(&self.zpool, &args, &[], Kind::Query)?;
        let text = format!("{}{}", out.stdout, out.stderr);
        if out.code != Some(0) {
            if text.contains("no pools available") {
                return Ok(Vec::new());
            }
            return Err(Error::Command {
                cmd: format!("{} {}", self.zpool, args.join(" ")),
                code: out.code,
                stderr: out.stderr.trim().to_string(),
            });
        }
        let mut pools = parse_importable(&text).map_err(|d| parse_err("zpool import", d))?;
        // A pool in a volume is its user's, such as a virtual machine's.
        pools.retain(|p| !p.devices.iter().any(|d| is_volume(d)));
        Ok(pools)
    }

    fn import(&self, guid: u64, read_only: bool) -> Result<()> {
        self.import_pool(false, guid, read_only)
    }

    fn take_over(&self, guid: u64, read_only: bool) -> Result<()> {
        self.import_pool(true, guid, read_only)
    }

    fn mount(&self, pool: &str) -> Result<()> {
        let mut result = Ok(());
        for f in self.filesystems(pool)? {
            // Checked one by one: a link can be in a dataset mounted just now.
            if f.wanted && !f.locked && f.outside(pool).is_none() {
                let mounted = self.zfs(Kind::Change, vec![s("mount"), f.name]);
                result = result.and(mounted.map(drop));
            }
        }
        result
    }

    fn unmounted(&self, pool: &str) -> Result<Vec<(String, String)>> {
        let left_out = |f: Filesystem| {
            let why = match f.outside(pool) {
                Some(why) => why,
                None if f.locked => LOCKED.into(),
                None => return None,
            };
            f.wanted.then_some((f.name, why))
        };
        Ok(self
            .filesystems(pool)?
            .into_iter()
            .filter_map(left_out)
            .collect())
    }

    fn load_key(&self, dataset: &str, key: &[u8]) -> Result<()> {
        // The key goes in on standard input, wherever the dataset says it is kept.
        let args = ["load-key", "-L", "prompt", dataset].map(s).into();
        self.exec_with(&self.zfs, args, key, Kind::Change).map(drop)
    }

    fn create_pool(&self, req: &CreatePool) -> Result<()> {
        let mut args = vec![s("create")];
        args.extend(kv_args("-o", &req.properties));
        args.extend(kv_args("-O", &req.root_properties));
        args.push(req.name.clone());
        args.extend(req.vdev_type.clone());
        args.extend(req.devices.iter().map(|d| d.display().to_string()));
        if !req.spares.is_empty() {
            args.push(s("spare"));
            args.extend(req.spares.iter().map(|d| d.display().to_string()));
        }
        self.zpool(Kind::Change, args).map(drop)
    }

    fn add_spare(&self, pool: &str, device: &Path) -> Result<()> {
        self.zpool(
            Kind::Change,
            vec![s("add"), s(pool), s("spare"), device.display().to_string()],
        )
        .map(drop)
    }

    fn add_vdev(&self, pool: &str, vdev_type: Option<&str>, devices: &[PathBuf]) -> Result<()> {
        let mut args = vec![s("add"), s(pool)];
        args.extend(vdev_type.map(s));
        args.extend(devices.iter().map(|d| d.display().to_string()));
        self.zpool(Kind::Change, args).map(drop)
    }

    fn attach(&self, pool: &str, vdev: &str, device: &Path) -> Result<()> {
        // A raidz vdev is named itself, and a mirror by one of its disks.
        let to = if vdev.starts_with("raidz") {
            s(vdev)
        } else {
            let status = self.status(pool, "-P")?;
            let disk = status
                .vdevs
                .iter()
                .find(|v| v.name == vdev)
                .and_then(|v| v.leaves().first().map(|l| l.name.clone()))
                .ok_or_else(|| Error::NotFound(format!("{vdev} is not in pool {pool}")))?;
            self.device_guid(&status, pool, &disk)?
        };
        self.zpool(
            Kind::Change,
            vec![s("attach"), s(pool), to, device.display().to_string()],
        )
        .map(drop)
    }

    fn replace(&self, pool: &str, old: &str, device: &Path) -> Result<()> {
        let guid = self.device_guid(&self.status(pool, "-P")?, pool, old)?;
        self.zpool(
            Kind::Change,
            vec![s("replace"), s(pool), guid, device.display().to_string()],
        )
        .map(drop)
    }

    fn datasets(&self, pool: &str) -> Result<Vec<String>> {
        let out = self.zfs(
            Kind::Query,
            vec![
                s("list"),
                s("-H"),
                s("-o"),
                s("name"),
                s("-t"),
                s("filesystem,volume"),
                s("-r"),
                s(pool),
            ],
        )?;
        Ok(out
            .lines()
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect())
    }

    fn properties_of(
        &self,
        datasets: &[String],
        keys: &[String],
    ) -> Result<BTreeMap<String, BTreeMap<String, PropValue>>> {
        let mut all: BTreeMap<String, BTreeMap<String, PropValue>> = (datasets.iter())
            .map(|d| (d.clone(), BTreeMap::new()))
            .collect();
        let keys: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
        let keys: Vec<&str> = keys.into_iter().collect();
        if keys.is_empty() {
            return Ok(all);
        }
        // Few enough that their names fit in one command line.
        for some in datasets.chunks(200) {
            let mut args = vec![s("get"), s("-H"), s("-p"), s("-o")];
            args.extend([s("name,property,value,source"), keys.join(",")]);
            args.extend(some.iter().map(|d| s(d)));
            let out = self.zfs(Kind::Query, args)?;
            let mut rows: BTreeMap<&str, usize> = BTreeMap::new();
            for line in out.lines().filter(|l| !l.is_empty()) {
                let bad = || parse_err("zfs get", format!("bad row {line:?}"));
                let f: Vec<&str> = line.split('\t').collect();
                let [name, key, value, source] = f[..] else {
                    return Err(bad());
                };
                let props = all.get_mut(name).ok_or_else(bad)?;
                *rows.entry(name).or_default() += 1;
                // As in `properties`: an unset user property.
                if value != "-" || source != "-" {
                    let value = PropValue {
                        value: value.to_string(),
                        source: source.to_string(),
                    };
                    props.insert(key.to_string(), value);
                }
            }
            // There is a row even for what is unset. Fewer means that some of
            // the answer is missing, which would read as unset.
            if let Some(d) = some
                .iter()
                .find(|d| rows.get(d.as_str()) != Some(&keys.len()))
            {
                return Err(parse_err("zfs get", format!("not all of {d} was listed")));
            }
        }
        Ok(all)
    }

    fn properties(&self, dataset: &str, keys: &[String]) -> Result<BTreeMap<String, PropValue>> {
        if keys.is_empty() {
            return Ok(BTreeMap::new());
        }
        let out = self.zfs(
            Kind::Query,
            vec![
                s("get"),
                s("-H"),
                s("-p"),
                s("-o"),
                s("property,value,source"),
                keys.join(","),
                s(dataset),
            ],
        )?;
        let mut props = BTreeMap::new();
        for line in out.lines().filter(|l| !l.is_empty()) {
            let f: Vec<&str> = line.split('\t').collect();
            let [key, value, source] = f[..] else {
                return Err(parse_err("zfs get", format!("bad row {line:?}")));
            };
            // Unset user properties come back as `-` with source `-`.
            if value == "-" && source == "-" {
                continue;
            }
            props.insert(
                key.to_string(),
                PropValue {
                    value: value.to_string(),
                    source: source.to_string(),
                },
            );
        }
        Ok(props)
    }

    fn create_dataset(&self, name: &str, props: &BTreeMap<String, String>) -> Result<()> {
        let mut args = vec![s("create"), s("-p")];
        args.extend(kv_args("-o", props));
        args.push(s(name));
        self.zfs(Kind::Change, args).map(drop)
    }

    fn create_volume(
        &self,
        name: &str,
        size: u64,
        sparse: bool,
        props: &BTreeMap<String, String>,
    ) -> Result<()> {
        let mut args = vec![s("create"), s("-p"), s("-V"), size.to_string()];
        if sparse {
            args.push(s("-s"));
        }
        args.extend(kv_args("-o", props));
        args.push(s(name));
        self.zfs(Kind::Change, args).map(drop)
    }

    fn set_property(&self, dataset: &str, key: &str, value: &str) -> Result<()> {
        self.zfs(
            Kind::Change,
            vec![s("set"), format!("{key}={value}"), s(dataset)],
        )
        .map(drop)
    }

    fn snapshots(&self, dataset: &str) -> Result<Vec<Snapshot>> {
        self.list_snapshots(&["-d", "1", dataset])
            .map_err(|e| match e {
                Error::Command { stderr, .. } if stderr.ends_with("dataset does not exist") => {
                    Error::NotFound(format!("dataset {dataset} does not exist"))
                }
                e => e,
            })
    }

    fn all_snapshots(&self) -> Result<Vec<Snapshot>> {
        self.list_snapshots(&[])
    }

    fn snapshot(&self, name: &str) -> Result<()> {
        self.zfs(
            Kind::Change,
            vec![s("snapshot"), s(crate::one_snapshot(name)?)],
        )
        .map(drop)
    }

    fn destroy(&self, name: &str) -> Result<()> {
        let args = vec![s("destroy"), s(crate::one_dataset(name)?)];
        self.zfs(Kind::Change, args).map(drop)
    }

    fn destroy_snapshot(&self, name: &str) -> Result<()> {
        self.zfs(
            Kind::Change,
            vec![s("destroy"), s(crate::one_snapshot(name)?)],
        )
        .map(drop)
    }

    fn rollback(&self, name: &str) -> Result<()> {
        self.zfs(
            Kind::Change,
            vec![s("rollback"), s(crate::one_snapshot(name)?)],
        )
        .map(drop)
    }

    fn points(&self, dataset: &str) -> Result<Vec<Point>> {
        let columns = "name,guid,createtxg,creation";
        let types = "snapshot,bookmark";
        let args = [
            "list", "-H", "-p", "-t", types, "-o", columns, "-d", "1", dataset,
        ];
        let out = self
            .zfs(Kind::Query, args.map(s).into())
            .map_err(|e| match e {
                Error::Command { stderr, .. } if stderr.ends_with("dataset does not exist") => {
                    Error::NotFound(format!("dataset {dataset} does not exist"))
                }
                e => e,
            })?;
        let mut points = out
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| {
                let bad = || parse_err("zfs list -t snapshot,bookmark", format!("bad line {l:?}"));
                let num = |v: &str| v.parse::<u64>().map_err(|_| bad());
                let [name, guid, txg, created] = l.split('\t').collect::<Vec<_>>()[..] else {
                    return Err(bad());
                };
                Ok(Point {
                    name: name.into(),
                    guid: num(guid)?,
                    txg: num(txg)?,
                    created: num(created)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        points.sort_by_key(|p| p.txg);
        Ok(points)
    }

    fn bookmark(&self, snapshot: &str, bookmark: &str) -> Result<()> {
        let (from, to) = (
            crate::one_snapshot(snapshot)?,
            crate::one_bookmark(bookmark)?,
        );
        self.zfs(Kind::Change, vec![s("bookmark"), s(from), s(to)])
            .map(drop)
    }

    fn destroy_bookmark(&self, name: &str) -> Result<()> {
        self.zfs(
            Kind::Change,
            vec![s("destroy"), s(crate::one_bookmark(name)?)],
        )
        .map(drop)
    }

    fn send(&self, snapshot: &str, base: Option<&str>, out: &mut dyn Write) -> Result<()> {
        let snapshot = crate::one_snapshot(snapshot)?;
        match base {
            None => self.send_to(&["send", "--raw", snapshot], out),
            Some(base) => {
                crate::one_snapshot(base).or_else(|_| crate::one_bookmark(base))?;
                self.send_to(&["send", "--raw", "-i", base, snapshot], out)
            }
        }
    }

    fn read_token(&self, token: &str) -> Result<Token> {
        let args = vec![s("send"), s("-nvt"), s(crate::one_token(token)?)];
        // It fails where the snapshot isn't, such as on the receiving host, but
        // only after it has said what the token asks for.
        let out = self.run(&self.zfs, &args, &[], Kind::Query)?;
        parse_token(&out.stdout).map_err(|why| {
            let said = out.stderr.lines().next().unwrap_or_default();
            parse_err("zfs send -nvt", format!("{why}; {said}"))
        })
    }

    fn resume_send(&self, token: &str, out: &mut dyn Write) -> Result<()> {
        self.send_to(&["send", "--raw", "-t", crate::one_token(token)?], out)
    }

    fn receive(&self, snapshot: &str, volume: bool, input: &mut dyn Read) -> Result<()> {
        let mut args = vec![s("receive"), s("-s"), s("-u")];
        let props = if volume { COPY_OF_VOLUME } else { COPY };
        args.extend(props.iter().flat_map(|p| [s("-o"), s(p)]));
        args.push(s(crate::one_snapshot(snapshot)?));
        let o = self.runner.write_to(&self.zfs, &args, input)?;
        match o.code {
            Some(0) => Ok(()),
            _ => Err(failed(format!("{} {}", self.zfs, args.join(" ")), o)),
        }
    }

    fn abandon_receive(&self, dataset: &str) -> Result<()> {
        self.zfs(Kind::Change, vec![s("receive"), s("-A"), s(dataset)])
            .map(drop)
    }

    fn scrub(&self, pool: &str) -> Result<()> {
        self.zpool(Kind::Change, vec![s("scrub"), s(pool)])
            .map(drop)
    }

    fn scan(&self, pool: &str) -> Result<Option<Scan>> {
        let out = self.zpool(
            Kind::Query,
            vec![s("status"), s("-j"), s("--json-int"), s(pool)],
        )?;
        parse_scan(&out, pool).map_err(|d| parse_err("zpool status -j", d))
    }

    fn features(&self, pool: &str) -> Result<Vec<String>> {
        let out = self.zpool(
            Kind::Query,
            vec![
                s("get"),
                s("-H"),
                s("-o"),
                s("property,value"),
                s("all"),
                s(pool),
            ],
        )?;
        Ok(out
            .lines()
            .filter_map(|l| {
                let (prop, value) = l.split_once('\t')?;
                let name = prop.strip_prefix("feature@")?;
                (value != "disabled").then(|| name.to_string())
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Replays canned outputs and records every command line it was asked to run.
    #[derive(Default)]
    struct Script {
        replies: Mutex<Vec<(i32, &'static str, &'static str)>>,
        calls: Mutex<Vec<String>>,
        timeouts: Mutex<Vec<Duration>>,
        inputs: Mutex<Vec<u8>>,
    }

    impl Script {
        fn new(replies: Vec<(i32, &'static str, &'static str)>) -> Self {
            Self {
                replies: Mutex::new(replies.into_iter().rev().collect()),
                calls: Mutex::default(),
                timeouts: Mutex::default(),
                inputs: Mutex::default(),
            }
        }
    }

    impl Runner for &Script {
        fn run_with(
            &self,
            program: &str,
            args: &[String],
            input: &[u8],
            timeout: Duration,
        ) -> io::Result<Output> {
            self.inputs.lock().unwrap().extend_from_slice(input);
            self.timeouts.lock().unwrap().push(timeout);
            self.calls
                .lock()
                .unwrap()
                .push(format!("{program} {}", args.join(" ")));
            let (code, stdout, stderr) =
                self.replies.lock().unwrap().pop().expect("unexpected call");
            Ok(Output {
                code: Some(code),
                stdout: stdout.into(),
                stderr: stderr.into(),
            })
        }

        fn read_from(
            &self,
            program: &str,
            args: &[String],
            out: &mut dyn Write,
        ) -> io::Result<Output> {
            let o = self.run_with(program, args, &[], Duration::ZERO)?;
            out.write_all(o.stdout.as_bytes())?;
            Ok(o)
        }

        fn write_to(
            &self,
            program: &str,
            args: &[String],
            input: &mut dyn Read,
        ) -> io::Result<Output> {
            let mut all = Vec::new();
            input.read_to_end(&mut all)?;
            self.run_with(program, args, &all, Duration::ZERO)
        }
    }

    const TOKEN: &str = "resume token contents:
nvlist version: 0
\tobject = 0x2
\toffset = 0x4e0000
\tbytes = 0x10128df60
\ttoguid = 0x3a
\ttoname = tank/a@nook-daily-1
\tcompressok = 1
\trawok = 1
";

    #[test]
    fn sends_and_receives_raw_and_never_forced() {
        let script = Script::new(vec![
            (0, "full", ""),
            (0, "some", ""),
            (0, "rest", ""),
            (0, "", ""),
            (1, "", "cannot receive: no\n"),
        ]);
        let z = CliZfs::new(&script);
        let mut out = Vec::new();
        z.send("tank/a@x", None, &mut out).unwrap();
        z.send("tank/a@y", Some("tank/a#x"), &mut out).unwrap();
        z.resume_send("1-e604ea4bf-e0", &mut out).unwrap();
        assert_eq!(out, b"fullsomerest");
        z.receive("vault/a@x", false, &mut &b"stream"[..]).unwrap();
        assert_eq!(*script.inputs.lock().unwrap(), b"stream");
        let e = z.receive("vault/a@x", true, &mut io::empty()).unwrap_err();
        assert!(e.to_string().contains("cannot receive: no"), "{e}");
        let receive = "zfs receive -s -u -o readonly=on -o canmount=noauto vault/a@x";
        assert_eq!(
            *script.calls.lock().unwrap(),
            [
                "zfs send --raw tank/a@x",
                "zfs send --raw -i tank/a#x tank/a@y",
                "zfs send --raw -t 1-e604ea4bf-e0",
                receive,
                "zfs receive -s -u -o readonly=on -o volmode=none vault/a@x",
            ]
        );
        for bad in ["-R", "", "--help", "1 2", "x"] {
            assert!(z.resume_send(bad, &mut out).is_err(), "{bad}");
            assert!(z.read_token(bad).is_err(), "{bad}");
        }
        assert!(z.send("tank/a", None, &mut out).is_err());
        assert!(z.send("tank/a@x", Some("-R"), &mut out).is_err());
        for bad in ["tank/a", "tank/a@x", "tank/a#", "#x", "tank/a#x,y"] {
            assert!(z.destroy_bookmark(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reads_what_a_token_asks_for() {
        let mut token = Token {
            snapshot: "tank/a@nook-daily-1".into(),
            guid: 0x3a,
            from_guid: 0,
        };
        assert_eq!(parse_token(TOKEN).unwrap(), token);
        token.from_guid = 0x39;
        let more = format!("{TOKEN}\tfromguid = 0x39\nfull send of x estimated size is 1K\n");
        assert_eq!(parse_token(&more).unwrap(), token);

        for (bad, why) in [
            (String::new(), "no contents"),
            (TOKEN.replace("\ttoguid = 0x3a\n", ""), "no toguid"),
            (format!("{TOKEN}\ttoguid = 0x1\n"), "twice"),
            (format!("{TOKEN}\ttoname = tank/b@x\n"), "twice"),
            (
                format!("{TOKEN}\tbook_redact_snaps = 0x1\n"),
                "isn't expected",
            ),
            (TOKEN.replace("@nook-daily-1", ""), "not a single snapshot"),
        ] {
            let e = parse_token(&bad).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
    }

    #[test]
    fn lists_snapshots_and_bookmarks_in_the_order_they_were_taken() {
        let script = Script::new(vec![
            (0, "tank/a@y\t2\t20\t200\ntank/a#x\t1\t10\t100\n", ""),
            (1, "", "cannot open 'tank/b': dataset does not exist\n"),
        ]);
        let z = CliZfs::new(&script);
        let points = z.points("tank/a").unwrap();
        assert_eq!(points[0].bookmark(), Some("x"));
        assert_eq!((points[0].guid, points[0].txg), (1, 10));
        assert_eq!(points[1].snapshot(), Some("y"));
        assert!(matches!(z.points("tank/b"), Err(Error::NotFound(_))));
    }

    #[cfg(unix)]
    #[test]
    fn system_runner_streams_both_ways_and_stops_when_the_other_end_does() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let sh = |script: &str| vec![s("-c"), s(script)];
        let mut out = Vec::new();
        let o = SystemRunner
            .read_from(
                "sh",
                &sh("head -c 300000 /dev/zero; echo no >&2; exit 3"),
                &mut out,
            )
            .unwrap();
        assert_eq!(
            (out.len(), o.code, o.stderr.as_str()),
            (300_000, Some(3), "no\n")
        );
        assert!(
            SystemRunner
                .read_from("sh", &sh("exec yes"), &mut Full)
                .is_err()
        );

        let mut zeros = io::repeat(0).take(300_000);
        let o = SystemRunner
            .write_to("sh", &sh("wc -c"), &mut zeros)
            .unwrap();
        assert_eq!(o.stdout.trim(), "300000");
        let o = SystemRunner
            .write_to("sh", &sh("echo why >&2; exit 1"), &mut io::repeat(0))
            .unwrap();
        assert_eq!((o.code, o.stderr.as_str()), (Some(1), "why\n"));
    }

    const STATUS: &str = "  pool: tank
 state: ONLINE
config:

\tNAME          STATE     READ WRITE CKSUM
\ttank          ONLINE       0     0     0
\t  /dev/sdb    ONLINE       0     0     0

errors: No known data errors
";

    #[test]
    fn lists_pools_with_status() {
        let script = Script::new(vec![
            (0, "tank\t42\tONLINE\t1000\t10\t990\toff\n", ""),
            (0, STATUS, ""),
        ]);
        let pools = CliZfs::new(&script).pools().unwrap();
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].guid, 42);
        assert!(!pools[0].read_only);
        assert_eq!(pools[0].status.device_paths(), ["/dev/sdb"]);
        assert_eq!(
            *script.calls.lock().unwrap(),
            [
                "zpool list -H -p -o name,guid,health,size,allocated,free,readonly",
                "zpool status -P -p tank"
            ]
        );
    }

    #[test]
    fn import_is_by_guid_and_never_forced() {
        let script = Script::new(vec![(0, "", "")]);
        CliZfs::new(&script)
            .with_search_dirs(vec!["/tmp/vdevs".into()])
            .import(42, true)
            .unwrap();
        let call = script.calls.lock().unwrap()[0].clone();
        assert_eq!(call, "zpool import -N -d /tmp/vdevs -o readonly=on 42");
        assert!(!call.contains("-f"));
    }

    #[test]
    fn taking_over_a_pool_forces_the_import() {
        let script = Script::new(vec![(0, "", "")]);
        CliZfs::new(&script).take_over(42, false).unwrap();
        assert_eq!(script.calls.lock().unwrap()[0], "zpool import -N -f 42");
    }

    #[test]
    fn mounts_only_what_belongs_under_the_pool() {
        let script = Script::new(vec![
            (
                0,
                "tank/etc\t/etc\ton\tno\t-\n\
                 tank\t/tank\ton\tno\t-\n\
                 tank/media\t/tank/media\ton\tno\t-\n\
                 tank/off\t/tank/off\tnoauto\tno\t-\n\
                 tank/open\t/tank/open\ton\tyes\tavailable\n\
                 tank/locked\t/tank/locked\ton\tno\tunavailable\n\
                 tank/none\tnone\ton\tno\t-\n\
                 tank/other\t/tanker\ton\tno\t-\n\
                 tank/up\t/tank/../etc\ton\tno\t-\n",
                "",
            ),
            (1, "", "cannot mount"),
            (0, "", ""),
        ]);
        CliZfs::new(&script).mount("tank").unwrap_err();
        assert_eq!(
            script.calls.lock().unwrap()[1..],
            ["zfs mount tank", "zfs mount tank/media"]
        );
    }

    #[test]
    fn says_why_datasets_stay_unmounted() {
        let script = Script::new(vec![(
            0,
            "rpool/ROOT/pve-1\t/\ton\tno\t-\n\
             rpool\t/rpool\ton\tyes\t-\n\
             rpool/locked\t/rpool/locked\ton\tno\tunavailable\n\
             rpool/next\t/rpool/next\ton\tno\t-\n\
             rpool/off\t/var\tnoauto\tno\t-\n\
             rpool/vz\t/var/lib/vz\ton\tyes\t-\n",
            "",
        )]);
        assert_eq!(
            CliZfs::new(&script).unmounted("rpool").unwrap(),
            [
                ("rpool/ROOT/pve-1".into(), "it mounts at /".into()),
                ("rpool/locked".into(), "its key isn't loaded".to_string()),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_pool_cant_lead_a_mount_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let pool = dir.join("tank");
        std::fs::create_dir(&pool).unwrap();
        std::os::unix::fs::symlink("/usr", pool.join("link")).unwrap();
        let outside = |at: &str| {
            let f = Filesystem {
                name: "tank/x".into(),
                mountpoint: pool.join(at),
                wanted: true,
                locked: false,
            };
            f.outside(&pool.to_str().unwrap()[1..])
        };
        assert_eq!(outside("new/deep"), None);
        for at in ["link", "link/new"] {
            assert!(outside(at).unwrap().ends_with("is a link to /usr"), "{at}");
        }
    }

    #[test]
    fn replaces_by_guid() {
        const BY_GUID: &str = "  pool: tank
 state: ONLINE
config:

\tNAME          STATE     READ WRITE CKSUM
\ttank          ONLINE       0     0     0
\t  77          ONLINE       0     0     0

errors: No known data errors
";
        let script = Script::new(vec![(0, STATUS, ""), (0, BY_GUID, ""), (0, "", "")]);
        CliZfs::new(&script)
            .replace("tank", "/dev/sdb", Path::new("/dev/disk/by-id/wwn-0x1"))
            .unwrap();
        assert_eq!(
            *script.calls.lock().unwrap(),
            [
                "zpool status -P -p tank",
                "zpool status -g -p tank",
                "zpool replace tank 77 /dev/disk/by-id/wwn-0x1"
            ]
        );

        let script = Script::new(vec![(0, STATUS, ""), (0, BY_GUID, "")]);
        CliZfs::new(&script)
            .replace("tank", "/dev/sdz", Path::new("/dev/disk/by-id/wwn-0x1"))
            .unwrap_err();
    }

    #[test]
    fn no_importable_pools_is_not_an_error() {
        let script = Script::new(vec![(1, "", "no pools available to import\n")]);
        assert!(CliZfs::new(&script).importable().unwrap().is_empty());
    }

    #[test]
    fn create_pool_args() {
        let script = Script::new(vec![(0, "", "")]);
        CliZfs::new(&script)
            .create_pool(&CreatePool {
                name: "tank".into(),
                vdev_type: Some("raidz2".into()),
                devices: vec!["/d/a".into(), "/d/b".into(), "/d/c".into()],
                spares: vec!["/d/s".into()],
                properties: [("ashift".to_string(), "12".to_string())].into(),
                root_properties: [("compression".to_string(), "zstd".to_string())].into(),
            })
            .unwrap();
        assert_eq!(
            script.calls.lock().unwrap()[0],
            "zpool create -o ashift=12 -O compression=zstd tank raidz2 /d/a /d/b /d/c spare /d/s"
        );
    }

    #[test]
    fn adds_vdevs_without_force() {
        let script = Script::new(vec![(0, "", ""), (0, "", "")]);
        let z = CliZfs::new(&script);
        z.add_vdev("tank", Some("raidz1"), &["/d/a".into(), "/d/b".into()])
            .unwrap();
        z.add_vdev("tank", None, &["/d/c".into()]).unwrap();
        assert_eq!(
            *script.calls.lock().unwrap(),
            ["zpool add tank raidz1 /d/a /d/b", "zpool add tank /d/c"]
        );
    }

    #[test]
    fn a_disk_is_attached_to_a_raidz_by_name_and_a_mirror_by_member() {
        let script = Script::new(vec![(0, "", "")]);
        CliZfs::new(&script)
            .attach("tank", "raidz1-0", Path::new("/d/c"))
            .unwrap();
        assert_eq!(
            *script.calls.lock().unwrap(),
            ["zpool attach tank raidz1-0 /d/c"]
        );

        let status = |a: &str, b: &str| -> &'static str {
            format!(
                "  pool: tank\n state: ONLINE\nconfig:\n\n\tNAME STATE READ WRITE CKSUM\n\ttank ONLINE 0 0 0\n\
                 \t  mirror-0 ONLINE 0 0 0\n\t    {a} ONLINE 0 0 0\n\t    {b} ONLINE 0 0 0\n\nerrors: No known data errors\n"
            )
            .leak()
        };
        let (paths, guids) = (status("/d/a1", "/d/b1"), status("11", "12"));
        let script = Script::new(vec![(0, paths, ""), (0, guids, ""), (0, "", "")]);
        CliZfs::new(&script)
            .attach("tank", "mirror-0", Path::new("/d/c"))
            .unwrap();
        assert_eq!(
            script.calls.lock().unwrap().last().unwrap(),
            "zpool attach tank 11 /d/c"
        );
    }

    #[test]
    fn a_key_is_never_an_argument() {
        let script = Script::new(vec![(0, "", "")]);
        CliZfs::new(&script).load_key("tank/a", b"secret").unwrap();
        assert_eq!(
            *script.calls.lock().unwrap(),
            ["zfs load-key -L prompt tank/a"]
        );
        assert_eq!(*script.inputs.lock().unwrap(), b"secret");

        let cat = |input: &[u8]| {
            SystemRunner
                .run_with("cat", &[], input, Duration::from_secs(10))
                .unwrap()
                .stdout
        };
        assert_eq!((cat(b"secret"), cat(b"")), ("secret".into(), String::new()));
    }

    #[test]
    fn properties_skip_unset_user_props() {
        let script = Script::new(vec![(
            0,
            "recordsize\t1048576\tlocal\ncompression\tzstd\tinherited from tank\nex:note\t-\t-\n",
            "",
        )]);
        let keys = vec!["recordsize".into(), "compression".into(), "ex:note".into()];
        let props = CliZfs::new(&script)
            .properties("tank/media", &keys)
            .unwrap();
        assert_eq!(props.len(), 2);
        assert_eq!(props["recordsize"].value, "1048576");
        assert_eq!(props["compression"].source, "inherited from tank");
    }

    #[test]
    fn properties_of_several_datasets_take_one_command() {
        let script = Script::new(vec![(
            0,
            "tank/a\tatime\toff\tlocal\ntank/a\tex:note\t-\t-\ntank/b\tatime\ton\tdefault\ntank/b\tex:note\t-\t-\n",
            "",
        )]);
        let names = ["tank/a".to_string(), "tank/b".to_string()];
        let keys = ["atime".to_string(), "ex:note".to_string()];
        let props = CliZfs::new(&script).properties_of(&names, &keys).unwrap();
        assert_eq!(props["tank/a"].len(), 1);
        assert_eq!(props["tank/b"]["atime"].value, "on");
        assert_eq!(
            script.calls.lock().unwrap().as_slice(),
            ["zfs get -H -p -o name,property,value,source atime,ex:note tank/a tank/b"]
        );
    }

    #[test]
    fn properties_of_several_datasets_must_all_be_listed() {
        let names = ["tank/a".to_string(), "tank/b".to_string()];
        let keys = ["atime".to_string(), "quota".to_string()];
        for listed in [
            "tank/a\tatime\toff\tlocal\ntank/a\tquota\t0\tdefault\n",
            "tank/a\tatime\toff\tlocal\ntank/a\tquota\t0\tdefault\ntank/b\tatime\ton\tdefault\n",
        ] {
            let script = Script::new(vec![(0, listed, "")]);
            CliZfs::new(&script)
                .properties_of(&names, &keys)
                .unwrap_err();
        }
    }

    #[test]
    fn scan_asks_for_whole_numbers() {
        let script = Script::new(vec![(
            0,
            r#"{"pools":{"tank":{"scan_stats":{"function":"SCRUB","state":"SCANNING","start_time":10,"end_time":0,"to_examine":100,"issued":25,"errors":0}}}}"#,
            "",
        )]);
        let scan = CliZfs::new(&script).scan("tank").unwrap().unwrap();
        assert_eq!((scan.state.as_str(), scan.issued), ("SCANNING", 25));
        assert_eq!(
            script.calls.lock().unwrap().as_slice(),
            ["zpool status -j --json-int tank"]
        );
    }

    #[test]
    fn features_are_those_enabled_or_active() {
        let script = Script::new(vec![(
            0,
            "size\t1000\nfeature@async_destroy\tenabled\nfeature@lz4_compress\tactive\nfeature@draid\tdisabled\n",
            "",
        )]);
        assert_eq!(
            CliZfs::new(&script).features("tank").unwrap(),
            ["async_destroy", "lz4_compress"]
        );
    }

    #[test]
    fn devices_that_are_volumes() {
        for d in [
            "zd0",
            "zd16p1",
            "/dev/zd0",
            "zvol/tank/vm",
            "/dev/zvol/tank/vm",
        ] {
            assert!(is_volume(d), "{d}");
        }
        for d in ["sdz", "zdisk", "mirror-0", "ata-zd0", "/dev/sda1"] {
            assert!(!is_volume(d), "{d}");
        }
    }

    #[test]
    fn destroys_one_dataset_and_nothing_that_depends_on_it() {
        let script = Script::new(vec![(0, "", "")]);
        let z = CliZfs::new(&script);
        for bad in [
            "tank",
            "-r/x",
            "tank/a@x",
            "tank/a#x",
            "tank/a -r",
            "tank/a%b",
        ] {
            assert!(z.destroy(bad).is_err(), "{bad}");
        }
        z.destroy("tank/k8s/pvc-1").unwrap();
        let calls = script.calls.lock().unwrap();
        assert_eq!(calls.as_slice(), ["zfs destroy tank/k8s/pvc-1"]);
    }

    #[test]
    fn creates_volumes() {
        let script = Script::new(vec![(0, "", ""), (0, "", "")]);
        let z = CliZfs::new(&script);
        let props = BTreeMap::from([("volblocksize".into(), "16384".into())]);
        z.create_volume("tank/a", 1 << 30, false, &props).unwrap();
        z.create_volume("tank/b", 1 << 30, true, &BTreeMap::new())
            .unwrap();
        assert_eq!(
            script.calls.lock().unwrap().as_slice(),
            [
                "zfs create -p -V 1073741824 -o volblocksize=16384 tank/a",
                "zfs create -p -V 1073741824 -s tank/b",
            ]
        );
    }

    #[test]
    fn command_failure_carries_stderr() {
        let script = Script::new(vec![(1, "", "cannot create 'tank/x': permission denied\n")]);
        let err = CliZfs::new(&script)
            .create_dataset("tank/x", &BTreeMap::new())
            .unwrap_err();
        assert!(err.to_string().contains("permission denied"), "{err}");
    }

    #[test]
    fn reads_and_writes_get_their_own_timeouts() {
        let script = Script::new(vec![(0, "", ""), (0, "", "")]);
        let zfs =
            CliZfs::new(&script).with_timeouts(Duration::from_secs(5), Duration::from_secs(500));
        zfs.datasets("tank").unwrap();
        zfs.set_property("tank", "atime", "off").unwrap();
        assert_eq!(
            *script.timeouts.lock().unwrap(),
            [Duration::from_secs(5), Duration::from_secs(500)]
        );
    }

    #[test]
    fn timeouts_are_reported_with_the_command() {
        struct Hang;
        impl Runner for Hang {
            fn run_with(&self, _: &str, _: &[String], _: &[u8], _: Duration) -> io::Result<Output> {
                Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"))
            }
        }
        let err = CliZfs::new(Hang).import(42, false).unwrap_err();
        assert!(
            matches!(&err, Error::Timeout { cmd, changing: true, .. } if cmd == "zpool import -N 42"),
            "{err}"
        );
        assert!(err.to_string().contains("plan again"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn system_runner_kills_commands_that_overrun() {
        let start = Instant::now();
        let err = SystemRunner
            .run("sleep", &[s("10")], Duration::from_millis(200))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(5));

        let out = SystemRunner
            .run(
                "sh",
                &[s("-c"), s("echo out; echo err >&2; exit 3")],
                Duration::from_secs(10),
            )
            .unwrap();
        assert_eq!(
            (out.code, out.stdout.as_str(), out.stderr.as_str()),
            (Some(3), "out\n", "err\n")
        );
    }

    #[test]
    fn snapshots_are_the_datasets_own_or_all() {
        let script = Script::new(vec![
            (
                0,
                "tank/a@x\t100\t0\t24576\ntank/a@y\t200\t512\t98304\n",
                "",
            ),
            (0, "", ""),
            (0, "tank/a@x\t100\t-\t24576\n", ""),
            (1, "", "cannot open 'tank/b': dataset does not exist\n"),
        ]);
        let z = CliZfs::new(&script);
        assert_eq!(
            z.snapshots("tank/a").unwrap()[1],
            Snapshot {
                name: "tank/a@y".into(),
                created: 200,
                used: 512,
                referenced: 98304,
            }
        );
        assert!(z.all_snapshots().unwrap().is_empty());
        assert_eq!(
            *script.calls.lock().unwrap(),
            [
                "zfs list -H -p -t snapshot -o name,creation,used,referenced -d 1 tank/a",
                "zfs list -H -p -t snapshot -o name,creation,used,referenced"
            ]
        );
        assert!(matches!(z.all_snapshots(), Err(Error::Parse { .. })));
        let gone = z.snapshots("tank/b").unwrap_err();
        assert!(matches!(gone, Error::NotFound(_)), "{gone}");
    }

    #[test]
    fn destroys_only_single_snapshots() {
        let script = Script::new(vec![(0, "", "")]);
        let z = CliZfs::new(&script);
        for bad in [
            "tank/a",
            "tank/a@",
            "@x",
            "tank/a@x%y",
            "tank/a@x,y",
            "tank/a@x@y",
        ] {
            assert!(z.destroy_snapshot(bad).is_err(), "{bad}");
        }
        z.destroy_snapshot("tank/a@nook-hourly-1").unwrap();
        assert_eq!(
            *script.calls.lock().unwrap(),
            ["zfs destroy tank/a@nook-hourly-1"]
        );
    }
}
