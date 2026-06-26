use std::{
    fs::{self},
    io::{self, BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use anyhow::Context;
use clap::{Parser, Subcommand};
use duct::cmd;
use mutually_exclusive_features::exactly_one_of;
use nix::{
    libc::{self, S_IWUSR},
    mount::{MsFlags, mount, umount},
    sched::{CloneFlags, unshare},
    sys::wait::{WaitStatus, waitpid},
    unistd::{ForkResult, fork},
};
use tracing::{Level, error, info, instrument};
use tracing_subscriber::FmtSubscriber;
use walkdir::WalkDir;
use xdgdir::BaseDir;

use crate::check::{perform_migrations, sync_v2_settings};

mod check;
mod migrate;

exactly_one_of!("v3", "photo", "designer", "publisher");

const MOUNT_FAIL_STATUS: i32 = 111;

pub(crate) const WINE: &str = env!("WINE");
pub(crate) const WINESERVER: &str = env!("WINESERVER");
pub(crate) const WINETRICKS: &str = env!("WINETRICKS");
pub(crate) const FUSE_OVERLAYFS: &str = env!("FUSE_OVERLAYFS");
pub(crate) const GNUTAR: &str = env!("GNUTAR");
pub(crate) const ZENITY: &str = env!("ZENITY");

pub(crate) static LOWER_DIR: LazyLock<PathBuf> = LazyLock::new(|| PathBuf::from(env!("LOWER_DIR")));

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Arguments {
    /// Make Wine far more verbose.
    #[arg(long)]
    verbose: bool,

    /// Use the native Wine Wayland driver (x11,wayland) instead of XWayland.
    /// Fixes HiDPI blur but is experimental — global hotkeys and the colour
    /// picker / magnifier may misbehave, and multi-monitor can wedge the surface.
    #[arg(long)]
    wayland: bool,

    /// Render into a fixed-size Wine virtual desktop. Stops Affinity
    /// resetting/crashing when dragged across monitors, since the window no
    /// longer triggers a display-mode change. Pass an explicit size
    /// (`--virtual-desktop 2560x1440`) or just `--virtual-desktop` to size it to
    /// the smallest connected monitor automatically.
    #[arg(long, value_name = "WxH", num_args = 0..=1, default_missing_value = "auto")]
    virtual_desktop: Option<String>,

    /// Specified tool to use. If none matches, defaults to the affinity application.
    #[command(subcommand)]
    subcommand: Option<Program>,

    /// Arguments for affinity application
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    affinity_arguments: Vec<String>,
}

#[derive(Subcommand, Debug)]
enum Program {
    /// Run wine within sandbox
    Wine {
        /// arguments to wine
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<String>,
    },
    /// Run winetricks within sandbox
    Winetricks {
        /// arguments to winetricks
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<String>,
    },
    /// Run wineboot within sandbox
    Wineboot {
        /// arguments to wineboot
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<String>,
    },
    /// Run wineserver within sandbox
    Wineserver {
        /// arguments to wineserver
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<String>,
    },
}

#[derive(Debug)]
enum ProgramToExecute {
    Affinity { arguments: Vec<String> },
    Other(Program),
}

#[derive(Debug)]
struct Paths {
    upper: PathBuf,
    work: PathBuf,
    wine_prefix: PathBuf,
}

impl Paths {
    fn ensure_created(&self) -> anyhow::Result<()> {
        let work_dir = self.work.join("work");

        if work_dir.is_dir() {
            let mut perms = fs::metadata(&work_dir)?.permissions();
            perms.set_mode(0o700);
            fs::set_permissions(&work_dir, perms).context("set workdir permissions")?;

            fs::remove_dir_all(&work_dir).context("delete workdir")?;
        }

        fs::create_dir_all(&self.upper).context("creating upper")?;
        fs::create_dir_all(&self.work).context("creating work")?;
        fs::create_dir_all(&self.wine_prefix).context("creating wine_prefix")?;

        Ok(())
    }
}

fn init_tracing(level: Level) {
    let subscriber = FmtSubscriber::builder().with_max_level(level).finish();

    tracing::subscriber::set_global_default(subscriber).expect("setting default subscriber failed");
}

/// Pick the smallest "WxH" by pixel area from a set of mode strings. Smallest so
/// a virtual desktop sized to it still fits on every monitor. Ignores garbage.
fn smallest_mode<'a>(modes: impl IntoIterator<Item = &'a str>) -> Option<String> {
    modes
        .into_iter()
        .filter_map(|mode| {
            let (w, h) = mode.trim().split_once('x')?;
            let (w, h) = (w.trim().parse::<u64>().ok()?, h.trim().parse::<u64>().ok()?);
            Some((w * h, format!("{w}x{h}")))
        })
        .min_by_key(|(area, _)| *area)
        .map(|(_, mode)| mode)
}

/// Smallest connected monitor's preferred resolution as "WxH", read from
/// `/sys/class/drm/*/{status,modes}` (no display-server connection needed).
/// The first line of `modes` is the preferred (native) mode, e.g. "2560x1440".
/// Returns None if nothing usable is found (caller falls back to a default).
fn detect_smallest_monitor() -> Option<String> {
    let modes: Vec<String> = fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| fs::read_to_string(e.path().join("status")).is_ok_and(|s| s.trim() == "connected"))
        .filter_map(|e| fs::read_to_string(e.path().join("modes")).ok())
        .filter_map(|m| m.lines().next().map(str::to_owned))
        .collect();

    smallest_mode(modes.iter().map(String::as_str))
}

fn make_env(expression: duct::Expression, wine_prefix: &Path, verbose: bool) -> duct::Expression {
    let expression = expression
        .env("WINEPREFIX", wine_prefix.display().to_string())
        // futex-based thread sync. Big smoothness win under load; Wine falls
        // back automatically if the kernel/build lacks futex2 support.
        .env("WINEFSYNC", "1");

    if verbose {
        return expression;
    }

    expression.env("WINEDEBUG", "-all,fixme-all".to_string())
}

/// Run `expression`, streaming its merged stdout/stderr, then wait for exit.
/// `print` sends output to stdout (the app); otherwise it goes to the log.
fn run_and_log(expression: duct::Expression, print: bool, what: &str) -> anyhow::Result<()> {
    let handle = expression.stderr_to_stdout().unchecked().reader()?;

    for line in BufReader::new(&handle).lines() {
        let line = line?;
        if print {
            println!("{line}");
        } else {
            info!("{line}");
        }
    }

    // EOF on the pipe means every writer closed it, i.e. the child exited, so
    // try_wait reliably reaps it here.
    let output = handle
        .try_wait()?
        .ok_or_else(|| anyhow::anyhow!("{what}: child still running after EOF"))?;

    if !output.status.success() {
        return Err(anyhow::anyhow!("{what} failed: {:?}", output.status));
    }

    Ok(())
}

#[instrument]
fn warmup_prefix_directories(destination: &PathBuf) -> io::Result<()> {
    for entry in WalkDir::new(&*LOWER_DIR).into_iter().filter_map(|e| e.ok()) {
        if !entry.file_type().is_dir() {
            continue;
        }

        let relative_path = entry.path().strip_prefix(&*LOWER_DIR).unwrap();
        let target_path = destination.join(relative_path);

        if let Err(err) = fs::create_dir_all(&target_path) {
            error!(target_path = ?target_path, err = ?err, "failed to create");
        }
    }

    Ok(())
}

#[instrument]
fn warmup_prefix_registry(destination: &PathBuf, user: &String) -> io::Result<()> {
    let important_files = vec!["system.reg", "user.reg", "userdef.reg", ".update-timestamp"];

    for file in important_files {
        let src_path = LOWER_DIR.join(file);
        let dst_path = destination.join(file);

        if !src_path.try_exists()? || dst_path.try_exists()? {
            continue;
        }

        let content = fs::read_to_string(&src_path)?;
        let modified_content = content.replace("nixbld", user);

        fs::write(&dst_path, modified_content)?;

        let mut perms = fs::metadata(&dst_path)?.permissions();
        let current_mode = perms.mode();

        // set write bit
        perms.set_mode(current_mode | S_IWUSR);
        fs::set_permissions(&dst_path, perms)?;
    }

    Ok(())
}

#[instrument(skip_all)]
fn wineboot_update(wine_prefix: &Path, verbose: bool) -> anyhow::Result<()> {
    run_and_log(
        make_env(cmd!(WINE, "wineboot", "--update"), wine_prefix, verbose),
        false,
        "wineboot --update",
    )
}

#[instrument(skip_all)]
fn execute(
    paths: &Paths,
    program: &ProgramToExecute,
    verbose: bool,
    wayland: bool,
    virtual_desktop: Option<&str>,
) -> anyhow::Result<()> {
    let user = std::env::var("USER")?;

    info!(user = ?user);

    if let Err(e) = warmup_prefix_directories(&paths.upper) {
        error!(error = %e, "warmup prefix directories failed (non-fatal)");
    };
    if let Err(e) = warmup_prefix_registry(&paths.upper, &user) {
        error!(error = %e, "warmup prefix registry failed (non-fatal)");
    };
    wineboot_update(&paths.wine_prefix, verbose)?;

    info!("finished warming & wineboot");

    perform_migrations(&paths.wine_prefix).context("performing migrations")?;

    if cfg!(not(feature = "v3")) {
        sync_v2_settings(&paths.wine_prefix, &user).context("sync v2 settings")?;
    }

    info!("finished pre-check");

    // Select the Wine graphics driver. "x11,wayland" tries the native Wayland
    // driver and falls back to X11; plain "x11" forces XWayland. Set explicitly
    // either way so toggling --wayland off restores X11 in the persisted prefix.
    let driver = if wayland { "x11,wayland" } else { "x11" };
    run_and_log(
        make_env(
            cmd!(
                WINE,
                "reg",
                "add",
                r"HKCU\Software\Wine\Drivers",
                "/v",
                "Graphics",
                "/t",
                "REG_SZ",
                "/d",
                driver,
                "/f"
            ),
            &paths.wine_prefix,
            verbose,
        ),
        false,
        "set graphics driver",
    )?;

    // Optional fixed-size virtual desktop. Keeps the whole app inside one root
    // window so dragging across monitors with differing scale doesn't trigger a
    // display-mode change (which otherwise resets/crashes Affinity). Setting the
    // Explorer "Desktop" name to empty restores normal rootless mode.
    let desktop_name = if virtual_desktop.is_some() {
        "Default"
    } else {
        ""
    };
    run_and_log(
        make_env(
            cmd!(
                WINE,
                "reg",
                "add",
                r"HKCU\Software\Wine\Explorer",
                "/v",
                "Desktop",
                "/t",
                "REG_SZ",
                "/d",
                desktop_name,
                "/f"
            ),
            &paths.wine_prefix,
            verbose,
        ),
        false,
        "set virtual desktop mode",
    )?;
    if let Some(resolution) = virtual_desktop {
        run_and_log(
            make_env(
                cmd!(
                    WINE,
                    "reg",
                    "add",
                    r"HKCU\Software\Wine\Explorer\Desktops",
                    "/v",
                    "Default",
                    "/t",
                    "REG_SZ",
                    "/d",
                    resolution,
                    "/f"
                ),
                &paths.wine_prefix,
                verbose,
            ),
            false,
            "set virtual desktop size",
        )?;
    }

    let application_handle = match program {
        ProgramToExecute::Affinity { arguments } => {
            let exe_suffix = if cfg!(feature = "v3") {
                "Affinity/AffinityHook.exe"
            } else if cfg!(feature = "photo") {
                "Photo 2/Photo.exe"
            } else if cfg!(feature = "publisher") {
                "Publisher 2/Publisher.exe"
            } else if cfg!(feature = "designer") {
                "Designer 2/Designer.exe"
            } else {
                unreachable!()
            };

            let exe_path = format!(
                "{}/drive_c/Program Files/Affinity/{}",
                paths.wine_prefix.display(),
                exe_suffix
            );

            info!("using exe {exe_path:?}");

            cmd(
                WINE,
                std::iter::once(exe_path).chain(arguments.iter().cloned()),
            )
        }
        ProgramToExecute::Other(Program::Wine { arguments }) => cmd(WINE, arguments),
        ProgramToExecute::Other(Program::Winetricks { arguments }) => cmd(WINETRICKS, arguments),
        ProgramToExecute::Other(Program::Wineboot { arguments }) => cmd(
            WINE,
            std::iter::once("wineboot".to_string()).chain(arguments.iter().cloned()),
        ),
        ProgramToExecute::Other(Program::Wineserver { arguments }) => cmd(WINESERVER, arguments),
    };

    run_and_log(
        make_env(application_handle, &paths.wine_prefix, verbose),
        true,
        "application process",
    )?;

    run_and_log(
        make_env(cmd!(WINESERVER, "-w"), &paths.wine_prefix, verbose),
        false,
        "wineserver -w",
    )?;

    Ok(())
}

#[instrument(skip_all, ret)]
fn make_mount_options(paths: &Paths) -> String {
    format!(
        "lowerdir={},upperdir={},workdir={}",
        LOWER_DIR.display(),
        paths.upper.display(),
        paths.work.display()
    )
}

#[instrument(skip(paths))]
fn cleanup_fuse(paths: &Paths) -> anyhow::Result<()> {
    let fusermount3 = cmd!(
        "/usr/bin/env",
        "fusermount3",
        "-u",
        "-z",
        paths.wine_prefix.display().to_string()
    )
    .stdout_to_stderr()
    .stderr_capture()
    .run();

    let success = match &fusermount3 {
        Ok(output) => {
            if output.status.success() {
                true
            } else {
                error!(status = %output.status, stderr = ?output.stderr, "`fusermount3` failed");
                false
            }
        }
        Err(err) => {
            error!(error = ?err, "`fusermount3` failed");
            false
        }
    };

    if !success {
        let fusermount = cmd!(
            "/usr/bin/env",
            "fusermount",
            "-u",
            "-z",
            paths.wine_prefix.display().to_string()
        )
        .stdout_to_stderr()
        .stderr_capture()
        .run()?;

        if !fusermount.status.success() {
            error!(status = %fusermount.status, stderr = ?String::from_utf8_lossy(&fusermount.stderr), "`fusermount2` failed");

            return Err(anyhow::anyhow!(
                "both `fusermount3` & `fusermount` failed! fusermount2: {:?}",
                String::from_utf8_lossy(&fusermount.stderr)
            ));
        }
    }

    info!("unmounted fuse cleanly");

    let _ = fs::remove_dir(&paths.wine_prefix)
        .inspect_err(|err| error!(error = ?err, "failed to remove wine_prefix"));

    Ok(())
}

#[instrument(skip_all)]
fn mount_run_unprivileged(
    paths: &Paths,
    program: &ProgramToExecute,
    verbose: bool,
    wayland: bool,
    virtual_desktop: Option<&str>,
) -> anyhow::Result<()> {
    run_and_log(
        cmd!(
            FUSE_OVERLAYFS,
            "-o",
            make_mount_options(paths),
            &paths.wine_prefix
        ),
        false,
        "fuse-overlayfs mount",
    )?;

    if let Err(err) = execute(paths, program, verbose, wayland, virtual_desktop) {
        error!(error = ?err, "Running with fuse failed.");
        let _ = cleanup_fuse(paths);
        return Err(anyhow::anyhow!(
            "failed to run application with `fuse-overlayfs`: {:?}",
            err
        ));
    };

    cleanup_fuse(paths)?;

    Ok(())
}

#[instrument(skip(paths))]
fn cleanup_privileged(paths: &Paths) {
    let _ = umount(&paths.wine_prefix)
        .inspect_err(|err| error!(error = ?err, "failed to unmount wine_prefix"));
    let _ = fs::remove_dir(&paths.wine_prefix)
        .inspect_err(|err| error!(error = ?err, "failed to remove wine_prefix"));
}

#[instrument(skip_all)]
fn mount_execute_privileged(
    paths: &Paths,
    program: &ProgramToExecute,
    verbose: bool,
    wayland: bool,
    virtual_desktop: Option<&str>,
) {
    match mount(
        Some("overlay"),
        &paths.wine_prefix,
        Some("overlay"),
        MsFlags::empty(),
        Some(make_mount_options(paths).as_str()),
    ) {
        Ok(_) => {
            if let Err(err) = execute(paths, program, verbose, wayland, virtual_desktop) {
                error!(error = ?err, "Running privileged failed.");
                cleanup_privileged(paths);
                std::process::exit(1);
            };
        }
        Err(err) => {
            error!(errorno = ?err, "Mount failed.");
            std::process::exit(MOUNT_FAIL_STATUS);
        }
    }

    cleanup_privileged(paths);
}

#[instrument(skip_all)]
fn mount_run_privileged(
    paths: &Paths,
    ids: (u32, u32),
    program: &ProgramToExecute,
    verbose: bool,
    wayland: bool,
    virtual_desktop: Option<&str>,
) -> anyhow::Result<()> {
    if let Err(err) = fs::write("/proc/self/setgroups", b"deny\n") {
        error!(error = ?err, "failed to write setgroups");
        mount_run_unprivileged(paths, program, verbose, wayland, virtual_desktop)?;
        return Ok(());
    }

    let uid_map = format!("0 {} 1\n", ids.0);
    if let Err(err) = fs::write("/proc/self/uid_map", uid_map) {
        error!(error = ?err, "failed to write uid_map");
        mount_run_unprivileged(paths, program, verbose, wayland, virtual_desktop)?;
        return Ok(());
    }

    let gid_map = format!("0 {} 1\n", ids.1);
    if let Err(err) = fs::write("/proc/self/gid_map", gid_map) {
        error!(error = ?err, "failed to write gid_map");
        mount_run_unprivileged(paths, program, verbose, wayland, virtual_desktop)?;
        return Ok(());
    }

    match unsafe { fork() } {
        Ok(ForkResult::Parent { child }) => match waitpid(child, None) {
            Ok(WaitStatus::Exited(_, status)) if status == MOUNT_FAIL_STATUS => {
                info!("Falling back on unprivileged due to failed mount");
                mount_run_unprivileged(paths, program, verbose, wayland, virtual_desktop)?;
            }
            Ok(WaitStatus::Exited(_, status)) => {
                std::process::exit(status);
            }
            Ok(WaitStatus::Signaled(_, signal, _)) => {
                info!(signal= ?signal, "child was killed by signal");
                std::process::exit(1);
            }
            Err(err) => {
                error!(errorno = ?err, "failed to wait for child");
                std::process::exit(1);
            }
            _ => {}
        },
        Ok(ForkResult::Child) => {
            unsafe {
                // make sure this namespace dies if the parent ends
                nix::libc::prctl(nix::libc::PR_SET_PDEATHSIG, nix::libc::SIGKILL);
            }
            mount_execute_privileged(paths, program, verbose, wayland, virtual_desktop);
            std::process::exit(0);
        }
        Err(err) => {
            error!(errorno = ?err, "Fork failed.");
            info!("Falling back on unprivileged");
            mount_run_unprivileged(paths, program, verbose, wayland, virtual_desktop)?;
        }
    }

    Ok(())
}

fn main() -> anyhow::Result<()> {
    let args = Arguments::parse();

    init_tracing(if args.verbose {
        Level::TRACE
    } else {
        Level::INFO
    });

    let base = BaseDir::new(if cfg!(feature = "v3") {
        "affinity-v3"
    } else {
        "affinity"
    })
    .expect("obtaining xdg basedir failed");

    let paths = Paths {
        upper: base.data,
        work: base.state,
        wine_prefix: base
            .runtime
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("affinity-nix-prefix-{}", std::process::id())),
    };

    info!(paths = ?paths);

    paths
        .ensure_created()
        .context("setting up tmp directories")?;
    migrate::migrate(&paths).context("migrating to new overlayfs runner")?;

    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };

    let unshare =
        unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWPID);

    let program = if let Some(subcommand) = args.subcommand {
        ProgramToExecute::Other(subcommand)
    } else {
        ProgramToExecute::Affinity {
            arguments: args.affinity_arguments,
        }
    };

    info!(program = ?program);

    // Resolve `--virtual-desktop` with no value (clap stores "auto") to a
    // detected monitor size, falling back to 1920x1080 if detection fails.
    let virtual_desktop = args.virtual_desktop.map(|v| {
        let resolved = if v == "auto" {
            detect_smallest_monitor().unwrap_or_else(|| {
                error!("could not detect monitor size, defaulting virtual desktop to 1920x1080");
                "1920x1080".to_string()
            })
        } else {
            v
        };
        info!(virtual_desktop = %resolved, "virtual desktop size");
        resolved
    });
    let virtual_desktop = virtual_desktop.as_deref();

    match unshare {
        Ok(()) => mount_run_privileged(
            &paths,
            (uid, gid),
            &program,
            args.verbose,
            args.wayland,
            virtual_desktop,
        ),
        Err(err) => {
            error!(errorno = ?err, "Unshare failed.");
            mount_run_unprivileged(&paths, &program, args.verbose, args.wayland, virtual_desktop)?;

            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::smallest_mode;

    #[test]
    fn smallest_mode_picks_least_area_and_skips_garbage() {
        assert_eq!(
            smallest_mode(["2560x1440", "1920x1080", "3840x2160"]).as_deref(),
            Some("1920x1080")
        );
        assert_eq!(
            smallest_mode(["2560x1440", "2560x1440"]).as_deref(),
            Some("2560x1440")
        );
        assert_eq!(
            smallest_mode(["garbage", "1280x720", ""]).as_deref(),
            Some("1280x720")
        );
        assert_eq!(smallest_mode(Vec::<&str>::new()).as_deref(), None);
    }
}
