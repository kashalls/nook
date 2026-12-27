//! nookctl: manage Nook hosts.

// `print!` panics once the reader has gone, as in `nookctl disks | head`.
#![deny(clippy::print_stdout)]

/// `print!` that drops the output if nothing reads it, so that the command
/// still does all of its work. False once the reader has gone.
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::output::write(format_args!($($arg)*))
    };
}

/// `println!`, the same way.
macro_rules! outln {
    ($($arg:tt)*) => {
        $crate::output::write(format_args!("{}\n", format_args!($($arg)*)))
    };
}

mod context;
mod copies;
mod dashboard;
mod image;
mod iscsi;
mod nvme;
mod output;
mod toolbox;
mod unlock;
mod upgrade;
mod user;
mod workload;

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, bail};
use clap::{Args, Parser, Subcommand};
use context::{Context, NookConfig, Overrides};
use nook_api::pki::approval;
use nook_api::v1alpha1::{
    self, ApplyRequest, DevicesRequest, DisksRequest, EventsRequest, GetConfigRequest,
    LocateRequest, LogCertificateRequestRequest, PlanRequest, PoolsRequest,
    ReplicationCertificateRequestRequest, SnapshotsRequest, VersionRequest, WorkloadAction,
};
use nook_api::{NookClient, pki};
use nook_config::Config;
use nook_plan::Plan;
use tonic::transport::Channel;

/// Manage Nook hosts.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(flatten)]
    conn: Conn,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args)]
struct Conn {
    /// Path to the nookconfig file.
    #[arg(long, global = true, env = "NOOKCONFIG")]
    nookconfig: Option<PathBuf>,
    /// Context to use instead of the current one.
    #[arg(long, global = true)]
    context: Option<String>,
    /// Host API address: host, host:port or https://host:port.
    #[arg(long, short = 'e', global = true, env = "NOOK_ENDPOINT")]
    endpoint: Option<String>,
    /// CA certificate that signed the host (PEM).
    #[arg(long, global = true)]
    ca: Option<PathBuf>,
    /// Client certificate (PEM).
    #[arg(long, global = true)]
    cert: Option<PathBuf>,
    /// Client private key (PEM).
    #[arg(long, global = true)]
    key: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show client and host versions.
    Version,
    /// List the host's disks and the pools they belong to.
    Disks {
        #[command(subcommand)]
        cmd: Option<DisksCmd>,
    },
    /// Show the USB serial ports and GPUs that a workload can be given.
    Devices,
    /// Show imported pools and pools available to import.
    Pools,
    /// List snapshots: when each was made, what deleting it would free, how
    /// much data it refers to, and what made it.
    Snapshots {
        /// Show only this dataset's own snapshots, not its children's. Default:
        /// every imported pool's.
        dataset: Option<String>,
    },
    /// What has happened on the host: pools, disks and workloads changing,
    /// snapshot policies run or failing, configs applied, upgrades and reboots.
    Events {
        /// Keep running and show new events as they happen.
        #[arg(long, short = 'f')]
        follow: bool,
    },
    /// A live view of the host: pools, vdevs, disks and what changes.
    Dashboard {
        /// Seconds between refreshes.
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..))]
        interval: u64,
    },
    /// Check a config file without contacting a host.
    Validate {
        #[arg(long, short = 'f')]
        file: PathBuf,
    },
    /// Show what applying a config would change. Changes nothing.
    Plan {
        #[arg(long, short = 'f')]
        file: PathBuf,
        /// Print the plan as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Apply a config. Destructive plans need --approve with the plan's hash.
    Apply {
        #[arg(long, short = 'f')]
        file: PathBuf,
        /// Hash of the plan you reviewed, from `nookctl plan`.
        #[arg(long)]
        approve: Option<String>,
    },
    /// Unlock an encrypted dataset until the host reboots. Asks for its
    /// passphrase, or reads it from standard input.
    Unlock {
        dataset: String,
        /// File with the key, for a dataset that was encrypted with one.
        #[arg(long)]
        key_file: Option<PathBuf>,
    },
    /// Show the Nook OS version running, installed and offered.
    Updates,
    /// Install a newer Nook OS version into the inactive slot.
    Upgrade {
        /// Version to install. Default: the newest offered.
        #[arg(long)]
        to: Option<String>,
        /// Reboot into it once installed, and wait for the host to come back.
        #[arg(long)]
        reboot: bool,
    },
    /// Reboot the host.
    Reboot {
        /// Into maintenance mode, until the next reboot: the API answers, but no
        /// pool is imported, and no share or workload starts.
        #[arg(long)]
        maintenance: bool,
    },
    /// Open a shell that is root on the host, or run a command in one.
    ///
    /// It's a container with tools, and with the host's files in /host. `host
    /// COMMAND` runs one of the host's own programs. Only the admin who opened
    /// it can use it, and it's gone once they leave.
    Toolbox {
        /// Another image, named with its digest. It needs sh, and setsid for a
        /// terminal. Nothing checks who made it.
        #[arg(long)]
        image: Option<String>,
        /// How long it may stay open: at most 12h.
        #[arg(long = "for", value_name = "TIME", default_value = "1h", value_parser = toolbox::limit)]
        seconds: u64,
        /// What to run instead of a shell.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// List the host's workloads and what each is doing.
    Workloads,
    /// Start, stop or restart a workload, or read its log.
    #[command(subcommand)]
    Workload(WorkloadCmd),
    /// List the users the host's config names, and who has a password.
    Users,
    /// Set the passwords users log in to file shares with.
    #[command(subcommand)]
    User(UserCmd),
    /// List the volumes shared over NVMe/TCP, and which machines have a key.
    Nvme,
    /// Make the key that a machine uses shared volumes with, and print it. Its
    /// old one stops working.
    NvmeKey {
        /// The machine's NQN, as in its /etc/nvme/hostnqn and in shares.nvme.
        host: String,
        /// Remove the key instead, so that the machine can't connect.
        #[arg(long)]
        remove: bool,
    },
    /// List the volumes shared over iSCSI, and which machines have a secret.
    Iscsi,
    /// Make the secret that a machine uses volumes with over iSCSI, and print
    /// it. Its old one stops working.
    IscsiSecret {
        /// The machine's IQN, as in shares.iscsi. It's the user name too.
        initiator: String,
        /// Remove the secret instead, so that the machine can't connect.
        #[arg(long)]
        remove: bool,
    },
    /// Print the request to sign the host's certificate for log servers that ask
    /// for one. The key stays on the host.
    LogRequest,
    /// Print the request to sign the host's certificate for fetching snapshots
    /// from another Nook host. The key stays on the host.
    ReplicationRequest,
    /// List the copies the host keeps of other hosts' datasets.
    Copies,
    /// Applied configuration.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Certificates for the host API.
    #[command(subcommand)]
    Pki(PkiCmd),
    /// Nook OS disk images.
    #[command(subcommand)]
    Image(ImageCmd),
}

#[derive(Subcommand)]
enum ImageCmd {
    /// Give an image, or a disk written from one, the keys of the host it will
    /// become: the server certificate and key, and the CA. On first boot the host
    /// seals them to its TPM and removes them from the disk.
    Prepare {
        /// Image file or disk to change in place.
        image: PathBuf,
        /// Directory written by `nookctl pki init`. ca-key.pem is never copied.
        #[arg(long)]
        pki: PathBuf,
    },
}

#[derive(Subcommand)]
enum DisksCmd {
    /// Turn on the locate light of a disk's bay, to find it in the rack.
    Locate {
        /// The disk's name, serial or WWN.
        disk: String,
        /// Turn the light off again.
        #[arg(long)]
        off: bool,
    },
}

#[derive(Subcommand)]
enum UserCmd {
    /// Ask for a user's new SMB password, or read it from standard input. Only
    /// its hash is sent to the host.
    Password {
        name: String,
        /// Remove the password, so that the user can't log in.
        #[arg(long)]
        remove: bool,
    },
}

#[derive(Subcommand)]
enum WorkloadCmd {
    /// Start a workload that was stopped.
    Start { name: String },
    /// Stop a workload until it is started again, changed or the host reboots.
    /// To stop it for good, take it out of the config.
    Stop { name: String },
    /// Stop a workload and start it again, with the same image.
    Restart { name: String },
    /// Undo a workload's last update: go back to the image it ran before, and
    /// its datasets to their snapshots from then.
    Rollback {
        name: String,
        /// Hash of the reviewed plan. What was written since the update is lost.
        #[arg(long)]
        approve: Option<String>,
    },
    /// Show what a workload wrote, and how getting its image went.
    Logs {
        name: String,
        /// How many of the latest lines to show.
        #[arg(long, short = 'n', default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=1000))]
        lines: u32,
        /// Keep running and show new lines as they come.
        #[arg(long, short = 'f')]
        follow: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the last applied config.
    Get,
}

#[derive(Subcommand)]
enum PkiCmd {
    /// Create a CA, a server certificate and an admin client certificate, and a context using them.
    Init {
        /// Directory to write the PEM files to.
        #[arg(long, short = 'o')]
        out: PathBuf,
        /// DNS name or IP address the host is reached by; repeat for several.
        #[arg(long = "san", required = true)]
        sans: Vec<String>,
        /// Name for the context; defaults to the first --san.
        #[arg(long = "context-name")]
        context_name: Option<String>,
        #[arg(long, default_value = "admin")]
        client_name: String,
        #[arg(long, default_value_t = 3650)]
        ca_days: u32,
        #[arg(long, default_value_t = 825)]
        days: u32,
        /// Overwrite existing files in the output directory.
        #[arg(long)]
        force: bool,
    },
    /// Issue another client certificate from an existing CA key.
    Client {
        #[arg(long)]
        ca_key: PathBuf,
        #[arg(long)]
        name: String,
        /// admin: the whole API. read: everything except apply. metrics: only the
        /// metrics endpoint, for Prometheus. replicate: only fetching snapshots, for
        /// another Nook host.
        #[arg(long, value_enum, default_value = "admin")]
        role: Role,
        /// Sign this request, from `nookctl replication-request`, instead of making
        /// a key. Its certificate is for that host's key.
        #[arg(long)]
        request: Option<PathBuf>,
        #[arg(long, short = 'o')]
        out: PathBuf,
        #[arg(long, default_value_t = 825)]
        days: u32,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Role {
    Admin,
    Read,
    Metrics,
    Replicate,
    Provision,
}

/// Exit codes beyond 0 (success) and 1 (error).
const EXIT_BLOCKED: u8 = 2;
const EXIT_NEEDS_APPROVAL: u8 = 3;

fn nookconfig_path(conn: &Conn) -> PathBuf {
    conn.nookconfig
        .clone()
        .unwrap_or_else(context::default_path)
}

fn resolve(conn: &Conn) -> anyhow::Result<Context> {
    NookConfig::load(&nookconfig_path(conn))?.resolve(&Overrides {
        context: conn.context.clone(),
        endpoint: conn.endpoint.clone(),
        ca: conn.ca.clone(),
        cert: conn.cert.clone(),
        key: conn.key.clone(),
    })
}

async fn client(conn: &Conn) -> anyhow::Result<NookClient<Channel>> {
    let c = resolve(conn)?;
    let read = |p: &Path| fs::read(p).with_context(|| format!("read {}", p.display()));
    nook_api::connect(&c.endpoint, &read(&c.ca)?, &read(&c.cert)?, &read(&c.key)?)
        .await
        .with_context(|| format!("connect to {}", c.endpoint))
}

fn read_config(file: &Path) -> anyhow::Result<String> {
    let yaml = fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
    Config::from_yaml(&yaml).with_context(|| format!("{}", file.display()))?;
    Ok(yaml)
}

/// The host's plan for `yaml`, checked to be labelled with the hash of the steps it shows.
async fn fetch_plan(c: &mut NookClient<Channel>, yaml: String) -> anyhow::Result<Plan> {
    let r = c
        .plan(PlanRequest { config_yaml: yaml })
        .await
        .map_err(status)?
        .into_inner();
    read_plan(&r.plan_json)
}

fn read_plan(json: &str) -> anyhow::Result<Plan> {
    let plan: Plan = serde_json::from_str(json)?;
    if !plan.digest().starts_with(&plan.hash) || plan.hash.len() != 16 {
        bail!("the host sent a plan whose hash does not match its steps");
    }
    Ok(plan)
}

/// Show a plan. Unless it can run now, returns what to exit with; `command`
/// runs it once it is approved.
fn review(plan: &Plan, approve: Option<String>, command: &str) -> anyhow::Result<Option<u8>> {
    out!("{}", output::plan(plan));
    if !plan.blockers.is_empty() {
        return Ok(Some(EXIT_BLOCKED));
    }
    match approve {
        None if plan.needs_approval() => {
            outln!(
                "\nNot applied. Review the plan, then run:\n  {command} --approve {}",
                plan.hash
            );
            Ok(Some(EXIT_NEEDS_APPROVAL))
        }
        Some(a) if a != plan.hash => bail!(
            "approval {a} does not match the current plan {}; the host or config changed since it was planned",
            plan.hash
        ),
        _ => Ok(None),
    }
}

fn status(s: tonic::Status) -> anyhow::Error {
    anyhow::anyhow!("{}", s.message())
}

fn write_file(path: &Path, contents: &str, secret: bool, force: bool) -> anyhow::Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true);
    if force {
        opts.create(true).truncate(true);
    } else {
        opts.create_new(true);
    }
    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = secret;
    let mut f = opts.open(path).with_context(|| {
        format!(
            "create {}{}",
            path.display(),
            if force {
                ""
            } else {
                " (use --force to overwrite)"
            }
        )
    })?;
    // `mode` only applies when the file is created; an overwritten key keeps
    // whatever permissions it had.
    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(contents.as_bytes())?;
    Ok(())
}

fn write_pem(
    dir: &Path,
    name: &str,
    pem: &pki::Pem,
    force: bool,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    let cert = dir.join(format!("{name}.pem"));
    let key = dir.join(format!("{name}-key.pem"));
    write_file(&cert, &pem.cert, false, force)?;
    write_file(&key, &pem.key, true, force)?;
    Ok((cert, key))
}

fn absolute(p: &Path) -> anyhow::Result<PathBuf> {
    Ok(std::path::absolute(p)?)
}

async fn run(cli: Cli) -> anyhow::Result<u8> {
    match cli.cmd {
        Cmd::Validate { file } => {
            read_config(&file)?;
            outln!("{} is valid", file.display());
        }
        Cmd::Version => {
            outln!("client: {}", env!("CARGO_PKG_VERSION"));
            let v = client(&cli.conn)
                .await?
                .version(VersionRequest {})
                .await
                .map_err(status)?
                .into_inner();
            outln!("host:   {} {} (commit {})", v.hostname, v.version, v.commit);
            if !v.image_version.is_empty() {
                outln!("image:  {}", v.image_version);
            }
            if v.maintenance {
                outln!("mode:   maintenance (`nookctl reboot` ends it)");
            }
        }
        Cmd::Disks {
            cmd: Some(DisksCmd::Locate { disk, off }),
        } => {
            client(&cli.conn)
                .await?
                .locate(LocateRequest {
                    disk: disk.clone(),
                    on: !off,
                })
                .await
                .map_err(status)?;
            let state = if off { "off" } else { "on" };
            outln!("Turned {state} the locate light of {disk}.");
        }
        Cmd::Disks { cmd: None } => {
            let r = client(&cli.conn)
                .await?
                .disks(DisksRequest {})
                .await
                .map_err(status)?
                .into_inner();
            out!("{}", output::disks(&r.disks));
        }
        Cmd::Devices => {
            let r = client(&cli.conn)
                .await?
                .devices(DevicesRequest {})
                .await
                .map_err(status)?
                .into_inner();
            out!("{}", output::devices(&r.devices));
        }
        Cmd::Pools => {
            let r = client(&cli.conn)
                .await?
                .pools(PoolsRequest {})
                .await
                .map_err(status)?
                .into_inner();
            out!("{}", output::pools(&r));
        }
        Cmd::Snapshots { dataset } => {
            let mut stream = client(&cli.conn)
                .await?
                .snapshots(SnapshotsRequest {
                    dataset: dataset.unwrap_or_default(),
                })
                .await
                .map_err(status)?
                .into_inner();
            let mut all = Vec::new();
            while let Some(s) = stream.message().await.map_err(status)? {
                all.push(s);
            }
            out!("{}", output::snapshots(&all));
        }
        Cmd::Events { follow } => {
            let mut stream = client(&cli.conn)
                .await?
                .events(EventsRequest { after: 0, follow })
                .await
                .map_err(status)?
                .into_inner();
            while let Some(e) = stream.message().await.map_err(status)? {
                // Following has no end of its own.
                if !outln!("{}", output::event(&e)) {
                    break;
                }
            }
        }
        Cmd::Dashboard { interval } => {
            let ctx = resolve(&cli.conn)?;
            dashboard::run(
                client(&cli.conn).await?,
                ctx.endpoint,
                std::time::Duration::from_secs(interval),
            )
            .await?;
        }
        Cmd::Plan { file, json } => {
            let yaml = read_config(&file)?;
            let plan = fetch_plan(&mut client(&cli.conn).await?, yaml).await?;
            if json {
                outln!("{}", serde_json::to_string_pretty(&plan)?);
            } else {
                out!("{}", output::plan(&plan));
                if plan.needs_approval() && plan.blockers.is_empty() {
                    outln!(
                        "\nTo apply: nookctl apply -f {} --approve {}",
                        file.display(),
                        plan.hash
                    );
                }
            }
            if !plan.blockers.is_empty() {
                return Ok(EXIT_BLOCKED);
            }
        }
        Cmd::Unlock { dataset, key_file } => {
            unlock::unlock(&cli.conn, &resolve(&cli.conn)?, dataset, key_file).await?;
        }
        Cmd::Updates => upgrade::updates(&cli.conn).await?,
        Cmd::Upgrade { to, reboot } => {
            let ctx = resolve(&cli.conn)?;
            upgrade::upgrade(&cli.conn, &ctx, to, reboot).await?;
        }
        Cmd::Reboot { maintenance } => {
            let ctx = resolve(&cli.conn)?;
            upgrade::reboot(&cli.conn, &ctx, maintenance).await?;
        }
        Cmd::Toolbox {
            image,
            seconds,
            command,
        } => {
            let ctx = resolve(&cli.conn)?;
            let code = toolbox::toolbox(&cli.conn, &ctx, image, seconds, command).await?;
            // Not waiting for a read of the terminal that is still going on.
            std::process::exit(code.into());
        }
        Cmd::Users => user::list(&cli.conn).await?,
        Cmd::LogRequest => {
            let mut c = client(&cli.conn).await?;
            let r = c.log_certificate_request(LogCertificateRequestRequest {});
            out!("{}", r.await.map_err(status)?.into_inner().pem);
        }
        Cmd::ReplicationRequest => {
            let mut c = client(&cli.conn).await?;
            let r = c.replication_certificate_request(ReplicationCertificateRequestRequest {});
            out!("{}", r.await.map_err(status)?.into_inner().pem);
        }
        Cmd::Copies => copies::list(&cli.conn).await?,
        Cmd::Nvme => nvme::list(&cli.conn).await?,
        Cmd::NvmeKey { host, remove } => {
            nvme::key(&cli.conn, &resolve(&cli.conn)?, host, remove).await?;
        }
        Cmd::Iscsi => iscsi::list(&cli.conn).await?,
        Cmd::IscsiSecret { initiator, remove } => {
            iscsi::secret(&cli.conn, &resolve(&cli.conn)?, initiator, remove).await?;
        }
        Cmd::User(UserCmd::Password { name, remove }) => {
            user::password(&cli.conn, &resolve(&cli.conn)?, name, remove).await?;
        }
        Cmd::Workloads => workload::list(&cli.conn).await?,
        Cmd::Workload(WorkloadCmd::Rollback { name, approve }) => {
            if let Some(code) =
                workload::roll_back(&cli.conn, &resolve(&cli.conn)?, name, approve).await?
            {
                return Ok(code);
            }
        }
        Cmd::Workload(WorkloadCmd::Logs {
            name,
            lines,
            follow,
        }) => workload::logs(&cli.conn, name, lines, follow).await?,
        Cmd::Workload(cmd) => {
            let (name, action) = match cmd {
                WorkloadCmd::Start { name } => (name, WorkloadAction::Start),
                WorkloadCmd::Stop { name } => (name, WorkloadAction::Stop),
                WorkloadCmd::Restart { name } => (name, WorkloadAction::Restart),
                WorkloadCmd::Logs { .. } | WorkloadCmd::Rollback { .. } => {
                    unreachable!("handled above")
                }
            };
            workload::act(&cli.conn, &resolve(&cli.conn)?, name, action).await?;
        }
        Cmd::Apply { file, approve } => {
            let yaml = read_config(&file)?;
            let ctx = resolve(&cli.conn)?;
            let mut c = client(&cli.conn).await?;
            let host = c
                .version(VersionRequest {})
                .await
                .map_err(status)?
                .into_inner()
                .hostname;
            let plan = fetch_plan(&mut c, yaml.clone()).await?;
            let command = format!("nookctl apply -f {}", file.display());
            if let Some(code) = review(&plan, approve, &command)? {
                return Ok(code);
            }
            // Sign the plan just shown, so that a different plan is never applied unseen.
            let approval = if plan.is_noop() {
                None
            } else {
                let key = fs::read_to_string(&ctx.key)
                    .with_context(|| format!("read {}", ctx.key.display()))?;
                let digest = plan.digest();
                let not_after = approval::deadline(approval::LIFETIME);
                Some(v1alpha1::Approval {
                    signature: approval::sign(&key, &digest, &host, not_after)?,
                    digest,
                    host,
                    not_after,
                })
            };
            if plan.steps.iter().any(|s| s.downloads_first()) {
                outln!("\nDownloading; what is being updated runs until its new image is ready.");
            }
            let r = c
                .apply(ApplyRequest {
                    config_yaml: yaml,
                    approval,
                })
                .await
                .map_err(status)?
                .into_inner();
            outln!(
                "\nApplied {} step(s); config generation {}.",
                r.steps_run,
                r.generation
            );
        }
        Cmd::Config(ConfigCmd::Get) => {
            let r = client(&cli.conn)
                .await?
                .get_config(GetConfigRequest {})
                .await
                .map_err(status)?
                .into_inner();
            if r.generation == 0 {
                bail!("no config has been applied to this host yet");
            }
            out!("# generation {}\n{}", r.generation, r.config_yaml);
        }
        Cmd::Image(ImageCmd::Prepare { image: path, pki }) => {
            let names = image::prepare(&path, &pki)?;
            outln!(
                "Wrote the server certificate, key and CA to {}.",
                path.display()
            );
            outln!("The host will answer as: {}.", names.join(", "));
            outln!(
                "Until its first boot seals them, anyone holding the disk can read the server key."
            );
        }
        Cmd::Pki(PkiCmd::Init {
            out,
            sans,
            context_name,
            client_name,
            ca_days,
            days,
            force,
        }) => {
            fs::create_dir_all(&out)?;
            let b = pki::generate(&sans, &client_name, ca_days, days)?;
            write_pem(&out, "ca", &b.ca, force)?;
            write_pem(&out, "server", &b.server, force)?;
            let (cert, key) = write_pem(&out, "client", &b.client, force)?;

            let path = nookconfig_path(&cli.conn);
            let mut tc = NookConfig::load(&path)?;
            let name = context_name.unwrap_or_else(|| sans[0].clone());
            tc.contexts.insert(
                name.clone(),
                Context {
                    endpoint: sans[0].clone(),
                    ca: absolute(&out.join("ca.pem"))?,
                    cert: absolute(&cert)?,
                    key: absolute(&key)?,
                },
            );
            tc.context = Some(name.clone());
            tc.save(&path)?;
            outln!(
                "Wrote ca, server and client certificates to {}",
                out.display()
            );
            outln!("Context {name:?} added to {} and selected.", path.display());
            outln!(
                "Start nookd with --tls-cert {0}/server.pem --tls-key {0}/server-key.pem --client-ca {0}/ca.pem",
                out.display()
            );
            outln!("Keep ca-key.pem offline: anyone holding it can issue admin certificates.");
        }
        Cmd::Pki(PkiCmd::Client {
            ca_key,
            name,
            role,
            request,
            out,
            days,
            force,
        }) => {
            if matches!(name.as_str(), "ca" | "server") {
                bail!("{name:?} would overwrite the {name} certificate; choose another --name");
            }
            let key = fs::read_to_string(&ca_key)
                .with_context(|| format!("read {}", ca_key.display()))?;
            fs::create_dir_all(&out)?;
            let role = match role {
                Role::Admin => pki::Role::Admin,
                Role::Read => pki::Role::Read,
                Role::Metrics => pki::Role::Metrics,
                Role::Replicate => pki::Role::Replicate,
                Role::Provision => pki::Role::Provision,
            };
            if let Some(request) = request {
                let pem = fs::read_to_string(&request)
                    .with_context(|| format!("read {}", request.display()))?;
                let cert = pki::sign_client(&key, &pem, &name, role, days)?;
                let file = out.join(format!("{name}.pem"));
                write_file(&file, &cert, false, force)?;
                outln!("Wrote {}", file.display());
                return Ok(0);
            }
            let pem = pki::issue_client(&key, &name, role, days)?;
            let (c, k) = write_pem(&out, &name, &pem, force)?;
            outln!("Wrote {} and {}", c.display(), k.display());
        }
    }
    Ok(0)
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            output::notice(format!("error: {e:#}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        super::Cli::command().debug_assert();
    }
}
