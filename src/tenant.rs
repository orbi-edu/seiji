//! Tenant accounts: provisioning and the privileged `exec-as` / `kill-as` helpers.
//!
//! The daemon runs unprivileged. sudoers lets it run exactly
//! `/usr/local/bin/seiji exec-as *` and `/usr/local/bin/seiji kill-as *` as root. Both refuse any
//! account that is not a member of the tenant group, is an admin, or is a system account, so the
//! daemon can never act as anyone but a tenant.
//!
//! macOS and Linux share the rules ([`check_tenant`]) and the privilege drop. They differ in the
//! lowest tenant uid, the admin groups, the account tools (`dscl` or `useradd`), and in `exec-as`:
//! on macOS it re-runs itself through `launchctl asuser`; Linux has no per-user launchd domain, so
//! `exec-as` drops at once.

use std::ffi::{CStr, CString, OsString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// Fixed, not configurable: the root helpers must not trust a daemon-writable config for who
/// counts as a tenant.
pub const TENANT_GROUP: &str = "seiji-tenants";
#[cfg(target_os = "macos")]
pub const OS_NAME: &str = "macOS";
#[cfg(not(target_os = "macos"))]
pub const OS_NAME: &str = "Linux";
#[cfg(target_os = "macos")]
const ADMIN_GID: u32 = 80;
/// Groups whose members can become root (`sudo` on Debian and Ubuntu, `wheel` on Fedora and Arch)
/// or read every log (`adm`). The root group (gid 0) counts too.
#[cfg(not(target_os = "macos"))]
const ADMIN_GROUPS: [&str; 3] = ["sudo", "wheel", "adm"];
#[cfg(target_os = "macos")]
const MIN_TENANT_UID: u32 = 501;
#[cfg(not(target_os = "macos"))]
const MIN_TENANT_UID: u32 = 1000;
#[cfg(target_os = "macos")]
const TENANT_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
#[cfg(not(target_os = "macos"))]
const TENANT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
#[cfg(target_os = "macos")]
const TENANT_SHELL: &str = "/bin/zsh";
#[cfg(not(target_os = "macos"))]
const TENANT_SHELL: &str = "/bin/sh";

/// The gid type of `getgrouplist` and `initgroups`: `int` on macOS, `gid_t` on Linux.
#[cfg(target_os = "macos")]
type GroupId = libc::c_int;
#[cfg(not(target_os = "macos"))]
type GroupId = libc::gid_t;

#[derive(Debug, Clone)]
pub struct OsAccount {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

pub fn lookup(name: &str) -> Result<Option<OsAccount>> {
    let cname = CString::new(name)?;
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwnam_r(cname.as_ptr(), &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) };
    if rc != 0 {
        bail!("getpwnam_r({name}) failed: {}", std::io::Error::from_raw_os_error(rc));
    }
    if result.is_null() {
        return Ok(None);
    }
    let home = unsafe { CStr::from_ptr(pwd.pw_dir) };
    Ok(Some(OsAccount {
        name: name.to_string(),
        uid: pwd.pw_uid,
        gid: pwd.pw_gid,
        home: PathBuf::from(std::ffi::OsStr::from_bytes(home.to_bytes())),
    }))
}

fn group_gid(group: &str) -> Result<Option<u32>> {
    let cname = CString::new(group)?;
    let gr = unsafe { libc::getgrnam(cname.as_ptr()) };
    Ok((!gr.is_null()).then(|| unsafe { (*gr).gr_gid }))
}

fn groups_of(account: &OsAccount) -> Result<Vec<u32>> {
    let cname = CString::new(account.name.as_str())?;
    let mut n: libc::c_int = 64;
    loop {
        let mut groups = vec![0 as GroupId; n as usize];
        let base = account.gid as GroupId;
        let rc = unsafe { libc::getgrouplist(cname.as_ptr(), base, groups.as_mut_ptr(), &mut n) };
        if rc >= 0 {
            groups.truncate(n as usize);
            // `int` to `u32` on macOS; already `u32` on Linux.
            #[allow(clippy::unnecessary_cast)]
            return Ok(groups.into_iter().map(|g| g as u32).collect());
        }
        n *= 2;
        if n > 4096 {
            bail!("too many groups for {}", account.name);
        }
    }
}

#[cfg(target_os = "macos")]
fn admin_gids() -> Result<Vec<u32>> {
    Ok(vec![ADMIN_GID])
}

/// The root group and every [`ADMIN_GROUPS`] entry that exists on this host.
#[cfg(not(target_os = "macos"))]
fn admin_gids() -> Result<Vec<u32>> {
    let mut gids = vec![0];
    for group in ADMIN_GROUPS {
        gids.extend(group_gid(group)?);
    }
    Ok(gids)
}

/// The tenant rules over facts already looked up: uid `MIN_TENANT_UID` or higher (so never root),
/// member of the tenant group, member of no admin group. `groups` includes the primary group.
fn check_tenant(name: &str, uid: u32, groups: &[u32], tenant_gid: u32, admin_gids: &[u32]) -> Result<()> {
    if uid < MIN_TENANT_UID {
        bail!("{name:?} is a system account");
    }
    if !groups.contains(&tenant_gid) {
        bail!("{name:?} is not in {TENANT_GROUP:?}");
    }
    if groups.iter().any(|g| admin_gids.contains(g)) {
        bail!("{name:?} is an admin; refusing");
    }
    Ok(())
}

/// The account must exist, be in [`TENANT_GROUP`], not be an admin and not be a system account.
pub fn validate_tenant(name: &str) -> Result<OsAccount> {
    let account = lookup(name)?.with_context(|| format!("no {OS_NAME} account {name:?}"))?;
    let tenant_gid = group_gid(TENANT_GROUP)?.with_context(|| format!("no group {TENANT_GROUP:?}"))?;
    check_tenant(name, account.uid, &groups_of(&account)?, tenant_gid, &admin_gids()?)?;
    Ok(account)
}

pub struct ExecArgs {
    pub user: String,
    /// Written by the tenant (after the privilege drop) with the process-group id.
    pub pidfile: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<String>,
    pub command: Vec<OsString>,
}

fn require_root() -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        bail!("must run as root (through sudo)");
    }
    Ok(())
}

/// Stage 1 (root, via sudo): re-exec through `launchctl asuser` so the command joins the tenant's
/// per-user launchd domain, where its CoreSimulatorService lives.
#[cfg(target_os = "macos")]
pub fn exec_as(args: ExecArgs) -> Result<()> {
    require_root()?;
    let account = validate_tenant(&args.user)?;
    let me = std::env::current_exe()?;
    let mut cmd = Command::new("/bin/launchctl");
    cmd.arg("asuser").arg(account.uid.to_string()).arg(me).arg("exec-drop").arg(&args.user);
    if let Some(p) = &args.pidfile {
        cmd.arg("--pidfile").arg(p);
    }
    if let Some(c) = &args.cwd {
        cmd.arg("--cwd").arg(c);
    }
    for e in &args.env {
        cmd.arg("--env").arg(e);
    }
    cmd.arg("--").args(&args.command);
    Err(cmd.exec()).context("exec launchctl asuser")
}

/// Linux has no per-user launchd domain: `exec-as` is the drop itself.
#[cfg(not(target_os = "macos"))]
pub fn exec_as(args: ExecArgs) -> Result<()> {
    exec_drop(args)
}

/// Stage 2 (root, inside the tenant's launchd domain on macOS): new session, drop to the tenant,
/// exec.
pub fn exec_drop(args: ExecArgs) -> Result<()> {
    require_root()?;
    let account = validate_tenant(&args.user)?;
    let (program, rest) = args.command.split_first().context("no command")?;

    let mut cmd = Command::new(program);
    cmd.args(rest).env_clear();
    cmd.env("HOME", &account.home)
        .env("USER", &account.name)
        .env("LOGNAME", &account.name)
        .env("SHELL", TENANT_SHELL)
        .env("PATH", TENANT_PATH);
    for e in &args.env {
        let (k, v) = e.split_once('=').with_context(|| format!("--env {e:?} is not K=V"))?;
        cmd.env(k, v);
    }
    let cwd = CString::new(args.cwd.as_deref().unwrap_or(&account.home).as_os_str().as_bytes())?;

    let pidfile = args.pidfile.clone();
    let user = CString::new(account.name.as_str())?;
    let (uid, gid) = (account.uid, account.gid);
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            drop_to(&user, uid, gid)?;
            // Everything below runs as the tenant, never as root: the paths come from the
            // unprivileged daemon, so the kernel checks them against the tenant's rights.
            if libc::chdir(cwd.as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if let Some(p) = &pidfile {
                std::fs::write(p, format!("{}\n", libc::getpid()))?;
                // The daemon reads it; the rest of the tenant's files stay private.
                std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
            }
            libc::umask(0o077);
            Ok(())
        });
    }
    Err(cmd.exec()).with_context(|| format!("exec {}", Path::new(program).display()))
}

/// `initgroups`, `setgid`, `setuid`, in that order, then proves root cannot be regained.
unsafe fn drop_to(user: &CStr, uid: u32, gid: u32) -> std::io::Result<()> {
    unsafe {
        if libc::initgroups(user.as_ptr(), gid as GroupId) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::setuid(0) == 0 || libc::geteuid() != uid || libc::getegid() != gid {
            return Err(std::io::Error::other("privilege drop did not stick"));
        }
    }
    Ok(())
}

/// Sends `signal` to process group `pgid` as the tenant: the kernel only lets it reach the
/// tenant's own processes.
pub fn kill_as(user: &str, pgid: i32, signal: i32) -> Result<()> {
    require_root()?;
    if pgid <= 1 {
        bail!("refusing pgid {pgid}");
    }
    let account = validate_tenant(user)?;
    let cuser = CString::new(user)?;
    unsafe {
        drop_to(&cuser, account.uid, account.gid).with_context(|| format!("dropping to {user}"))?;
        if libc::killpg(pgid, signal) != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                bail!("killpg({pgid}, {signal}): {err}");
            }
        }
    }
    Ok(())
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program).args(args).output().with_context(|| format!("running {program}"))?;
    if !out.status.success() {
        bail!(
            "{program} {} failed: {}{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `[A-Za-z0-9_-]` only, and no leading `-`, so the name never reads as an option of the account
/// tools.
fn check_account_name(os_user: &str) -> Result<()> {
    if os_user.is_empty()
        || os_user.starts_with('-')
        || !os_user.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("account names may only use [A-Za-z0-9_-] and may not start with -");
    }
    Ok(())
}

/// Smallest uid above every existing one, and at least 600.
#[cfg(target_os = "macos")]
fn next_uid() -> Result<u32> {
    let out = run("/usr/bin/dscl", &[".", "-list", "/Users", "UniqueID"])?;
    let max = out.lines().filter_map(|l| l.split_whitespace().last()?.parse::<u32>().ok()).max().unwrap_or(0);
    Ok((max + 1).max(600))
}

/// Creates the tenant group and a hidden, non-admin macOS account in it that cannot log in,
/// with a private home. Re-running it repairs a tenant account. It refuses to touch an existing
/// account that is not already a tenant. Must run as root.
#[cfg(target_os = "macos")]
pub fn provision(os_user: &str) -> Result<OsAccount> {
    require_root()?;
    check_account_name(os_user)?;
    if group_gid(TENANT_GROUP)?.is_none() {
        run("/usr/sbin/dseditgroup", &["-o", "create", "-r", "Seiji tenants", TENANT_GROUP])?;
    }
    let record = format!("/Users/{os_user}");
    match lookup(os_user)? {
        Some(_) => {
            validate_tenant(os_user).with_context(|| {
                format!("{os_user:?} already exists and is not a Seiji tenant account; refusing to change it")
            })?;
        }
        None => {
            // No password and no login shell: the account only owns processes and files.
            let uid = next_uid()?.to_string();
            let home = format!("/Users/{os_user}");
            let attrs: [(&str, &str); 5] = [
                ("UniqueID", &uid),
                ("PrimaryGroupID", "20"),
                ("RealName", "Seiji tenant"),
                ("NFSHomeDirectory", &home),
                ("UserShell", "/usr/bin/false"),
            ];
            run("/usr/bin/dscl", &[".", "-create", &record])?;
            for (key, value) in attrs {
                run("/usr/bin/dscl", &[".", "-create", &record, key, value])?;
            }
            run("/usr/sbin/dseditgroup", &["-o", "edit", "-a", os_user, "-t", "user", TENANT_GROUP])?;
        }
    }
    // Password is a protected attribute on current macOS. Disable authentication explicitly.
    run("/usr/bin/dscl", &[".", "-create", &record, "AuthenticationAuthority", ";DisabledUser;"])?;
    run("/usr/bin/dscl", &[".", "-create", &record, "IsHidden", "1"])?;
    run("/usr/sbin/createhomedir", &["-c", "-u", os_user])?;
    let account = validate_tenant(os_user)?;
    let home = account.home.to_string_lossy().into_owned();
    // Private home: other tenants (and the daemon) cannot read it; the daemon goes through exec-as.
    run("/bin/chmod", &["700", &home])?;
    Ok(account)
}

/// Creates the tenant group and a non-admin Linux account with it as the primary group (so the
/// nftables rule of the install docs can match tenant sockets by group), a locked password, no
/// login shell, a private home, and the `kvm` group when the host has one (the Android emulator
/// opens `/dev/kvm`). Re-running it repairs a tenant account. It refuses to touch an existing
/// account that is not already a tenant. Must run as root.
#[cfg(not(target_os = "macos"))]
pub fn provision(os_user: &str) -> Result<OsAccount> {
    require_root()?;
    check_account_name(os_user)?;
    if group_gid(TENANT_GROUP)?.is_none() {
        run("/usr/sbin/groupadd", &["--system", TENANT_GROUP])?;
    }
    match lookup(os_user)? {
        Some(_) => {
            validate_tenant(os_user).with_context(|| {
                format!("{os_user:?} already exists and is not a Seiji tenant account; refusing to change it")
            })?;
        }
        None => {
            let home = format!("/home/{os_user}");
            let args =
                ["--create-home", "--home-dir", &home, "--gid", TENANT_GROUP, "--comment", "Seiji tenant", os_user];
            run("/usr/sbin/useradd", &args)?;
        }
    }
    // No password, no login shell and the tenant group as the primary group, also on an account
    // that had others: the account only owns processes and files.
    let mut usermod = vec!["--lock", "--shell", "/usr/sbin/nologin", "--gid", TENANT_GROUP];
    if group_gid("kvm")?.is_some() {
        usermod.extend(["--append", "--groups", "kvm"]);
    }
    usermod.push(os_user);
    run("/usr/sbin/usermod", &usermod)?;
    let account = validate_tenant(os_user)?;
    private_home(&account)?;
    Ok(account)
}

/// Mode `0700`: other tenants (and the daemon) cannot read the home; the daemon goes through
/// exec-as. The home must be a directory the tenant owns, not a symlink; a missing one is created.
#[cfg(not(target_os = "macos"))]
fn private_home(account: &OsAccount) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let home = &account.home;
    match std::fs::symlink_metadata(home) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(home).with_context(|| format!("creating {}", home.display()))?;
            std::os::unix::fs::chown(home, Some(account.uid), Some(account.gid))?;
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", home.display())),
        Ok(m) if !m.is_dir() => bail!("{} is not a directory", home.display()),
        Ok(m) if m.uid() != account.uid => bail!("{} is not owned by {}", home.display(), account.name),
        Ok(_) => {}
    }
    std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("chmod 700 {}", home.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TENANTS: u32 = 900;
    const ADMIN: u32 = 27;

    fn check(uid: u32, groups: &[u32]) -> Result<()> {
        check_tenant("t", uid, groups, TENANTS, &[0, ADMIN])
    }

    #[test]
    fn a_tenant_passes() {
        check(MIN_TENANT_UID, &[MIN_TENANT_UID, TENANTS]).unwrap();
        check(MIN_TENANT_UID + 500, &[100, TENANTS, 9]).unwrap();
    }

    #[test]
    fn system_accounts_and_root_are_refused() {
        for uid in [0, 1, MIN_TENANT_UID - 1] {
            let err = check(uid, &[TENANTS]).unwrap_err();
            assert_eq!(err.to_string(), "\"t\" is a system account");
        }
    }

    #[test]
    fn accounts_outside_the_tenant_group_are_refused() {
        let err = check(MIN_TENANT_UID, &[MIN_TENANT_UID, 100]).unwrap_err();
        assert_eq!(err.to_string(), "\"t\" is not in \"seiji-tenants\"");
    }

    #[test]
    fn admins_are_refused() {
        for groups in [[TENANTS, ADMIN], [ADMIN, TENANTS], [0, TENANTS]] {
            let err = check(MIN_TENANT_UID, &groups).unwrap_err();
            assert_eq!(err.to_string(), "\"t\" is an admin; refusing");
        }
    }

    #[test]
    fn the_platform_minimum_uid() {
        assert_eq!(MIN_TENANT_UID, if cfg!(target_os = "macos") { 501 } else { 1000 });
    }

    #[test]
    fn the_platform_admin_groups_include_the_known_ones() {
        let gids = admin_gids().unwrap();
        if cfg!(target_os = "macos") {
            assert_eq!(gids, [80]);
        } else {
            assert!(gids.contains(&0));
            for group in ["sudo", "wheel", "adm"] {
                if let Some(gid) = group_gid(group).unwrap() {
                    assert!(gids.contains(&gid), "{group}");
                }
            }
        }
    }

    #[test]
    fn account_names_cannot_be_options_or_paths() {
        check_account_name("seiji-alice_2").unwrap();
        for bad in ["", "-alice", "a/b", "a b", "a.b", "ali\u{e7}e"] {
            check_account_name(bad).unwrap_err();
        }
    }

    #[test]
    fn helpers_refuse_without_root() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let args = || ExecArgs {
            user: "nobody".into(),
            pidfile: None,
            cwd: None,
            env: vec![],
            command: vec!["/usr/bin/true".into()],
        };
        for err in [exec_as(args()).unwrap_err(), exec_drop(args()).unwrap_err(), kill_as("nobody", 2, 15).unwrap_err()]
        {
            assert_eq!(err.to_string(), "must run as root (through sudo)");
        }
    }

    #[test]
    fn validate_tenant_refuses_root_and_unknown_accounts() {
        // Root is either a system account or, on a host without the group, fails at the group.
        let err = validate_tenant("root").unwrap_err().to_string();
        assert!(err == "\"root\" is a system account" || err == "no group \"seiji-tenants\"", "{err}");
        let err = validate_tenant("seiji-no-such-account").unwrap_err();
        assert_eq!(err.to_string(), format!("no {OS_NAME} account \"seiji-no-such-account\""));
    }
}
