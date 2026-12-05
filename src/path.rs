//! Directory utilities. This library contains functions for locating configuration directories,
//! for testing if a command with a given name can be found in the PATH, and various other
//! path-related issues.

use crate::env::{EnvMode, EnvSetMode, EnvStack, Environment, FALLBACK_PATH};
use crate::expand::expand_tilde;
use crate::flog::{flog, flogf};
use crate::prelude::*;
use crate::wutil::{normalize_path, path_normalize_for_cd, waccess, wdirname, wstat};
use cfg_if::cfg_if;
use fish_widestring::{HOME_DIRECTORY, wcs2osstring, wcs2zstring};
use nix::errno::Errno;
use nix::unistd::AccessFlags;
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::prelude::*;
#[cfg(windows)]
use osfd_win::prelude::*;
use std::path::PathBuf;
use std::sync::LazyLock;

pub struct ValidatedPath<'a> {
    pub path: &'a wstr,
    pub ok: bool,
}

/// Returns the user configuration directory for fish. If the directory or one of its parents
/// doesn't exist, they are first created.
pub fn path_get_config() -> ValidatedPath<'static> {
    CONFIG_DIRECTORY.validated_path()
}

/// Returns the user data directory for fish. If the directory or one of its parents doesn't exist,
/// they are first created.
///
/// Volatile files presumed to be local to the machine, such as the fish_history will be stored in this directory.
pub fn path_get_data() -> ValidatedPath<'static> {
    DATA_DIRECTORY.validated_path()
}

/// Returns the user cache directory for fish. If the directory or one of its parents doesn't exist,
/// they are first created.
///
/// Volatile files presumed to be local to the machine such as all the
/// generated_completions, will be stored in this directory.
pub fn path_get_cache() -> ValidatedPath<'static> {
    CACHE_DIRECTORY.validated_path()
}

#[derive(Clone, Copy, PartialEq)]
pub enum DirRemoteness {
    /// directory status is unknown
    Unknown,
    /// directory is known local
    Local,
    /// directory is known remote
    Remote,
}

/// Return the remoteness of the fish data directory.
/// This will be remote for filesystems like NFS, SMB, etc.
pub fn path_get_data_remoteness() -> DirRemoteness {
    DATA_DIRECTORY.remoteness
}

/// Emit any errors if config directories are missing.
/// Use the given environment stack to ensure this only occurs once.
pub fn path_emit_config_directory_messages(vars: &EnvStack) {
    for (base_directory, which_dir, custom_error_msg, xdg_var) in [
        (
            &*DATA_DIRECTORY,
            L!("data"),
            wgettext!("can not save history"),
            L!("XDG_DATA_HOME"),
        ),
        (
            &*CONFIG_DIRECTORY,
            L!("config"),
            wgettext!("can not save universal variables or functions"),
            L!("XDG_CONFIG_HOME"),
        ),
        (
            &*CACHE_DIRECTORY,
            L!("cache"),
            wgettext!("can not save caching data"),
            L!("XDG_CACHE_HOME"),
        ),
    ] {
        if let Some(error) = &base_directory.err {
            maybe_issue_path_warning(
                which_dir,
                custom_error_msg,
                base_directory.used_xdg,
                xdg_var,
                &base_directory.path,
                error,
                vars,
            );
        }
        if base_directory.remoteness == DirRemoteness::Remote {
            flog!(path, which_dir, "path appears to be on a network volume");
        }
    }
}

/// We separate this from path_create() for two reasons. First it's only caused if there is a
/// problem, and thus is not central to the behavior of that function. Second, we only want to issue
/// the message once. If the current shell starts a new fish shell (e.g., by running `fish -c` from
/// a function) we don't want that subshell to issue the same warnings.
fn maybe_issue_path_warning(
    which_dir: &wstr,
    custom_error_msg: &wstr,
    using_xdg: bool,
    xdg_var: &wstr,
    path: &wstr,
    error: &std::io::Error,
    vars: &EnvStack,
) {
    let warning_var_name = L!("_FISH_WARNED_").to_owned() + which_dir;
    if vars
        .getf(&warning_var_name, EnvMode::GLOBAL_EXPORTED)
        .is_some()
    {
        return;
    }
    vars.set_one(
        &warning_var_name,
        EnvSetMode::new_at_early_startup(EnvMode::GLOBAL_EXPORTED),
        L!("1").to_owned(),
    );

    flog!(error, custom_error_msg);
    if path.is_empty() {
        flog!(
            warning_path,
            wgettext_fmt!("Unable to locate the %s directory.", which_dir)
        );
        flog!(
            warning_path,
            wgettext_fmt!(
                "Please set the %s or HOME environment variable before starting fish.",
                xdg_var
            )
        );
    } else {
        let env_var = if using_xdg { xdg_var } else { L!("HOME") };
        flog!(
            warning_path,
            wgettext_fmt!(
                "Unable to locate %s directory derived from $%s: '%s'.",
                which_dir,
                env_var,
                path
            )
        );
        flog!(
            warning_path,
            wgettext_fmt!("The error was '%s'.", error.to_string())
        );
        flog!(
            warning_path,
            wgettext_fmt!(
                "Please set $%s to a directory where you have write access.",
                env_var
            )
        );
    }
    eprintf!("\n");
}

/// In the Cygwin/MSYS2 path model the Windows executable extension (`.exe`, `.com`, …) is
/// transparent: a command named `sh` that resolves on disk to `sh.exe` is *presented* as
/// `/usr/bin/sh`, not `/usr/bin/sh.exe`. `path_get_path`/`path_get_paths` feed the user-facing and
/// existence-only callers (`type`, `command -v`/`-a`, completion, highlighting), so they strip an
/// extension that command resolution *appended* — i.e. one the command name did not already carry.
/// The exec path uses `path_try_get_path` directly and keeps the real extension so `CreateProcessW`
/// still receives an actual file.
#[cfg(windows)]
fn present_resolved_path(cmd: &wstr, resolved: WString) -> WString {
    // A command name that already carries an executable extension was matched literally; preserve it.
    if has_executable_extension(cmd) {
        return resolved;
    }
    for ext in executable_extensions() {
        if resolved.len() > ext.len() && ascii_ci_ends_with(&resolved, ext) {
            return resolved.as_char_slice()[..resolved.len() - ext.len()]
                .iter()
                .copied()
                .collect();
        }
    }
    resolved
}

#[cfg(not(windows))]
fn present_resolved_path(_cmd: &wstr, resolved: WString) -> WString {
    resolved
}

/// Finds the path of an executable named `cmd`, by looking in $PATH taken from `vars`.
/// Returns the path if found, none if not.
pub fn path_get_path(cmd: &wstr, vars: &dyn Environment) -> Option<WString> {
    let result = path_try_get_path(cmd, vars);
    if result.err.is_some() {
        None
    } else {
        Some(present_resolved_path(cmd, result.path))
    }
}

/// Finds the path of an executable named `cmd`, by looking in $PATH taken from `vars`.
/// On success, err will be 0 and the path is returned.
/// On failure, we return the "best path" with err set appropriately.
/// For example, if we find a non-executable file, we will return its path and EACCESS.
/// If no candidate path is found, path will be empty and err will be set to ENOENT.
/// Possible err values are taken from access().
pub struct GetPathResult {
    pub err: Option<Errno>,
    pub path: WString,
}
impl GetPathResult {
    fn new(err: Option<Errno>, path: WString) -> Self {
        Self { err, path }
    }
}

pub fn path_try_get_path(cmd: &wstr, vars: &dyn Environment) -> GetPathResult {
    if let Some(path) = vars.get(L!("PATH")) {
        // On Windows, resolve a small set of commands that fishbowl ships its own
        // native implementation of — currently `kill`, whose MSYS counterpart only
        // understands Cygwin pids and so cannot signal a fish-spawned process — from
        // fish's own program directory ("libexec") first, shadowing the like-named
        // coreutil. Restricted to that allow-list so general command resolution (and
        // the user-visible $PATH) is otherwise untouched.
        #[cfg(windows)]
        if is_fishbowl_libexec_command(cmd) {
            if let Some(libexec) = fish_libexec_dir() {
                let list = path.as_list();
                let mut paths: Vec<WString> = Vec::with_capacity(list.len() + 1);
                paths.push(libexec.to_owned());
                paths.extend(list.iter().cloned());
                return path_get_path_core(cmd, &paths);
            }
        }
        path_get_path_core(cmd, path.as_list())
    } else {
        path_get_path_core(cmd, &FALLBACK_PATH)
    }
}

/// Commands for which fishbowl provides a native, Win32-aware replacement that must
/// win over the MSYS coreutil of the same name (see [`fish_libexec_dir`]).
#[cfg(windows)]
fn is_fishbowl_libexec_command(cmd: &wstr) -> bool {
    cmd == L!("kill")
}

/// Fish's own program directory ("libexec") in fish's POSIX path view, resolved
/// once from the running executable. `None` if the executable path cannot be
/// determined.
#[cfg(windows)]
fn fish_libexec_dir() -> Option<&'static wstr> {
    static DIR: LazyLock<Option<WString>> = LazyLock::new(|| {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        Some(WString::from_str(&posix_rt::pathconv::win_to_posix(
            dir.as_os_str(),
        )))
    });
    DIR.as_ref().map(|w| w.as_utfstr())
}

fn path_check_executable(path: &wstr) -> Result<(), std::io::Error> {
    if waccess(path, AccessFlags::X_OK).is_err() {
        return Err(std::io::Error::last_os_error());
    }

    let buff = wstat(path)?;

    if buff.file_type().is_file() {
        // Windows has no execute permission bit, so `access(X_OK)` succeeds for any
        // readable file (e.g. a plain text file). Mirroring Cygwin/MSYS, a file is
        // executable if its name carries a %PATHEXT% extension *or* it begins with a
        // `#!` shebang; otherwise reject it so the shell reports "exists but is not an
        // executable file" instead of trying to spawn an un-runnable file.
        #[cfg(windows)]
        if !is_executable_file(path) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok(())
    } else {
        Err(ErrorKind::PermissionDenied.into())
    }
}

/// Windows executable extensions taken from `%PATHEXT%` (e.g. `.COM;.EXE;.BAT;.CMD`),
/// used to resolve a bare command name such as `cmd` to `cmd.exe`. POSIX has no
/// analogue, so this is compiled in on Windows only. The list is parsed once and
/// returned by shared reference — command resolution calls this 30+ times per
/// lookup, so it must not allocate.
#[cfg(windows)]
fn executable_extensions() -> &'static [WString] {
    static EXTS: std::sync::OnceLock<Vec<WString>> = std::sync::OnceLock::new();
    EXTS.get_or_init(|| {
        std::env::var("PATHEXT")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .filter(|s| !s.is_empty())
            .map(WString::from_str)
            .collect()
    })
    .as_slice()
}

#[cfg(windows)]
fn executable_extensions_wide() -> &'static [Vec<u16>] {
    static EXTS_WIDE: std::sync::OnceLock<Vec<Vec<u16>>> = std::sync::OnceLock::new();
    EXTS_WIDE
        .get_or_init(|| {
            executable_extensions()
                .iter()
                .map(|ext| ext.to_string().encode_utf16().collect())
                .collect()
        })
        .as_slice()
}

/// Case-insensitive (ASCII) `s.ends_with(suffix)` over wide strings, allocation
/// free — used for the per-candidate `%PATHEXT%` suffix test on the hot path.
#[cfg(windows)]
fn ascii_ci_ends_with(s: &wstr, suffix: &wstr) -> bool {
    let s = s.as_char_slice();
    let suf = suffix.as_char_slice();
    if s.len() < suf.len() {
        return false;
    }
    s[s.len() - suf.len()..]
        .iter()
        .zip(suf.iter())
        .all(|(a, b)| a.to_ascii_lowercase() == b.to_ascii_lowercase())
}

/// True if `path` ends with one of the %PATHEXT% executable extensions (case-insensitive).
#[cfg(windows)]
fn has_executable_extension(path: &wstr) -> bool {
    executable_extensions()
        .iter()
        .any(|ext| ascii_ci_ends_with(path, ext))
}

/// True if the file at POSIX `path` begins with a `#!` shebang. The first two
/// bytes are read through the POSIX->native translating open so the same path
/// model the rest of fish uses applies. Used to treat extension-less scripts as
/// executable, exactly as Cygwin/MSYS does.
#[cfg(windows)]
fn file_has_shebang(path: &wstr) -> bool {
    use std::io::Read;
    let native = posix_rt::pathconv::posix_to_win(wcs2osstring(path));
    match std::fs::File::open(native) {
        Ok(mut f) => {
            let mut buf = [0u8; 2];
            f.read_exact(&mut buf).is_ok() && &buf == b"#!"
        }
        Err(_) => false,
    }
}

/// Cygwin/MSYS executability test for a regular file: a `%PATHEXT%` extension
/// *or* a `#!` shebang makes it runnable, even though Windows has no x-bit.
#[cfg(windows)]
fn is_executable_file(path: &wstr) -> bool {
    has_executable_extension(path) || file_has_shebang(path)
}

/// Return all the paths that match the given command.
/// Whether `cmd` denotes a path (so the `$PATH` search is skipped). POSIX recognises
/// only `/`; on Windows a command is also a path if it contains `\` or is drive-
/// qualified (`C:\...` or `C:foo`), so native paths like `C:\bin\fish.exe` aren't
/// mistaken for bare command names and PATH-searched.
fn command_is_path(cmd: &wstr) -> bool {
    if cmd.contains('/') {
        return true;
    }
    #[cfg(windows)]
    {
        if cmd.contains('\\') {
            return true;
        }
        let cs = cmd.as_char_slice();
        if cs.len() >= 2 && cs[1] == ':' && cs[0].is_ascii_alphabetic() {
            return true;
        }
    }
    false
}

pub fn path_get_paths(cmd: &wstr, vars: &dyn Environment) -> Vec<WString> {
    flogf!(path, "path_get_paths('%s')", cmd);
    let mut paths = vec![];

    // If the command has a slash, it must be an absolute or relative path and thus we don't bother
    // looking for matching commands in the PATH var.
    if command_is_path(cmd) && path_check_executable(cmd).is_ok() {
        paths.push(present_resolved_path(cmd, cmd.to_owned()));
        return paths;
    }

    let Some(path_var) = vars.get(L!("PATH")) else {
        return paths;
    };
    for path in path_var.as_list() {
        if path.is_empty() {
            continue;
        }
        let mut path = path.clone();
        append_path_component(&mut path, cmd);
        if path_check_executable(&path).is_ok() {
            paths.push(present_resolved_path(cmd, path));
        } else {
            // On Windows, also accept `cmd` resolving to `cmd.exe` etc. via PATHEXT.
            #[cfg(windows)]
            for ext in executable_extensions() {
                let mut cand = path.clone();
                cand.push_utfstr(ext);
                if path_check_executable(&cand).is_ok() {
                    paths.push(present_resolved_path(cmd, cand));
                    break;
                }
            }
        }
    }

    paths
}

fn path_get_path_core<S: AsRef<wstr>>(cmd: &wstr, pathsv: &[S]) -> GetPathResult {
    let noent_res = GetPathResult::new(Some(Errno::ENOENT), WString::new());
    // Test if the given path can be executed.
    // Return 0 on success, an errno value on failure.
    let test_path = |path: &wstr| -> Result<(), Errno> {
        if waccess(path, AccessFlags::X_OK).is_err() {
            return Err(Errno::last());
        }
        let Ok(md) = wstat(path) else {
            return Err(Errno::last());
        };
        if md.is_file() {
            #[cfg(windows)]
            if !is_executable_file(path) {
                return Err(Errno::EACCES);
            }
            Ok(())
        } else {
            Err(Errno::EACCES)
        }
    };

    // Resolve `base` to an executable file. On Windows a bare name like `cmd` is
    // not itself a file, so if the literal path is not executable we retry with
    // each %PATHEXT% extension (`cmd.exe`, `cmd.bat`, …) and return the first hit.
    // On success the *resolved* path (with extension) is returned, so the caller
    // hands CreateProcessW a real file. On other platforms this is just test_path.
    #[cfg(windows)]
    let mut wide_buf: Vec<u16> = Vec::with_capacity(260);
    #[cfg(windows)]
    let mut resolve = |base: &wstr| -> Result<WString, Errno> {
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        const ERROR_PATH_NOT_FOUND: u32 = 3;

        posix_rt::pathconv::posix_to_wide(&wcs2osstring(base), &mut wide_buf);
        let base_len = wide_buf.len().saturating_sub(1);
        let first_err = match posix_rt::pathconv::file_attributes_wide(&wide_buf) {
            Ok(attrs) => {
                if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    match test_path(base) {
                        Ok(()) => return Ok(base.to_owned()),
                        Err(e) => e,
                    }
                } else if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                    Errno::EACCES
                } else if is_executable_file(base) {
                    return Ok(base.to_owned());
                } else {
                    Errno::EACCES
                }
            }
            Err(ERROR_PATH_NOT_FOUND) => return Err(Errno::ENOENT),
            Err(win_err) => posix_rt::errno::Errno::from_windows(win_err),
        };

        for (ext, ext_wide) in executable_extensions()
            .iter()
            .zip(executable_extensions_wide().iter())
        {
            wide_buf.truncate(base_len);
            wide_buf.extend_from_slice(ext_wide);
            wide_buf.push(0);
            if let Ok(attrs) = posix_rt::pathconv::file_attributes_wide(&wide_buf) {
                if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    let mut cand = base.to_owned();
                    cand.push_utfstr(ext);
                    if test_path(&cand).is_ok() {
                        return Ok(cand);
                    }
                } else if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                    let mut cand = base.to_owned();
                    cand.push_utfstr(ext);
                    return Ok(cand);
                }
            }
        }
        Err(first_err)
    };
    #[cfg(not(windows))]
    let resolve = |base: &wstr| -> Result<WString, Errno> {
        let first = test_path(base);
        if first.is_ok() {
            return Ok(base.to_owned());
        }
        Err(first.unwrap_err())
    };

    if cmd.is_empty() {
        return noent_res;
    }

    // Commands cannot contain NUL byte.
    if cmd.contains('\0') {
        return noent_res;
    }

    // If the command has a slash, it must be an absolute or relative path and thus we don't bother
    // looking for a matching command.
    if command_is_path(cmd) {
        return match resolve(cmd) {
            Ok(resolved) => GetPathResult::new(None, resolved),
            Err(err) => GetPathResult::new(Some(err), cmd.to_owned()),
        };
    }

    let mut best = noent_res;
    for next_path in pathsv {
        let next_path: &wstr = next_path.as_ref();
        if next_path.is_empty() {
            continue;
        }
        let mut proposed_path = next_path.to_owned();
        append_path_component(&mut proposed_path, cmd);
        match resolve(&proposed_path) {
            Ok(resolved) => {
                // We found one.
                return GetPathResult::new(None, resolved);
            }
            Err(err) => {
                if err != Errno::ENOENT && best.err == Some(Errno::ENOENT) {
                    // Keep the first *interesting* error and path around.
                    // ENOENT isn't interesting because not having a file is the normal case.
                    // Ignore if the parent directory is already inaccessible.
                    if waccess(wdirname(&proposed_path), AccessFlags::X_OK).is_ok() {
                        best = GetPathResult::new(Some(err), proposed_path);
                    }
                }
            }
        }
    }
    best
}

/// Returns the full path of the specified directory, using the CDPATH variable as a list of base
/// directories for relative paths.
///
/// \param dir The name of the directory.
/// \param wd The working directory. The working directory must end with a slash.
/// \param vars The environment variables to use (for the CDPATH variable)
/// Return the command, or none if no path resolves to a directory.
pub fn path_get_cdpath(dir: &wstr, wd: &wstr, vars: &dyn Environment) -> Option<WString> {
    if dir.is_empty() {
        return None;
    }
    assert_eq!(wd.chars().next_back(), Some('/'));
    let paths = path_apply_cdpath(dir, wd, vars);

    for a_dir in paths {
        if let Ok(md) = wstat(&a_dir) {
            if md.is_dir() {
                return Some(a_dir);
            }
        }
    }

    None
}

/// Returns the given directory with all CDPATH components applied.
pub fn path_apply_cdpath(dir: &wstr, wd: &wstr, env_vars: &dyn Environment) -> Vec<WString> {
    let mut paths = vec![];
    if dir.chars().next() == Some('/') {
        // Absolute path.
        paths.push(dir.to_owned());
    } else if dir.starts_with(L!("./"))
        || dir.starts_with(L!("../"))
        || [L!("."), L!("..")].contains(&dir)
    {
        // Path is relative to the working directory.
        paths.push(path_normalize_for_cd(wd, dir));
    } else {
        // Respect CDPATH.
        let mut cdpathsv = vec![];
        if let Some(cdpaths) = env_vars.get(L!("CDPATH")) {
            cdpathsv = cdpaths.as_list().to_vec();
        }
        // Always append $PWD
        cdpathsv.push(L!(".").to_owned());
        for path in cdpathsv {
            let mut abspath = WString::new();
            // We want to return an absolute path (see issue 6220)
            if ![Some('/'), Some('~')].contains(&path.chars().next()) {
                abspath = wd.to_owned();

                // Do not add a second slash if `wd` already ends with one
                // (typically, when it's the root directory).
                // This could result in unwanted paths (e.g. `//<path>`, which
                // on Windows, is a remote directory).
                if abspath.chars().next_back() != Some('/') {
                    abspath.push('/');
                }
            }
            abspath.push_utfstr(&path);

            expand_tilde(&mut abspath, env_vars);
            if abspath.is_empty() {
                continue;
            }
            abspath = normalize_path(&abspath, true);

            let mut whole_path = abspath;
            append_path_component(&mut whole_path, dir);
            paths.push(whole_path);
        }
    }
    paths
}

/// Returns the path resolved as an implicit cd command, or none() if none. This requires it to
/// start with one of the allowed prefixes (., .., ~) and resolve to a directory.
pub fn path_as_implicit_cd(path: &wstr, wd: &wstr, vars: &dyn Environment) -> Option<WString> {
    let mut exp_path = path.to_owned();
    expand_tilde(&mut exp_path, vars);
    if exp_path.starts_with(L!("/"))
        || exp_path.starts_with(L!("./"))
        || exp_path.starts_with(L!("../"))
        || exp_path.ends_with(L!("/"))
        || exp_path == ".."
    {
        // These paths can be implicit cd, so see if you cd to the path. Note that a single period
        // cannot (that's used for sourcing files anyways).
        return path_get_cdpath(&exp_path, wd, vars);
    }
    None
}

/// Remove double slashes and trailing slashes from a path, e.g. transform foo//bar/ into foo/bar.
/// The string is modified in-place.
pub fn path_make_canonical(path: &mut WString) {
    let chars: &mut [char] = path.as_char_slice_mut();

    // Turn runs of slashes into a single slash.
    let mut written = 0;
    let mut prev_was_slash = false;
    for read in 0..chars.len() {
        let c = chars[read];
        let is_slash = c == '/';
        if prev_was_slash && is_slash {
            continue;
        }
        // This is either the first slash in a run, or not a slash at all.
        chars[written] = c;
        written += 1;
        prev_was_slash = is_slash;
    }
    if written > 1 {
        path.truncate(written - usize::from(prev_was_slash));
    }
}

/// Check if two paths are equivalent, which means to ignore runs of multiple slashes (or trailing
/// slashes).
pub fn paths_are_equivalent(p1: &wstr, p2: &wstr) -> bool {
    let p1 = p1.as_char_slice();
    let p2 = p2.as_char_slice();

    if p1 == p2 {
        return true;
    }

    // Ignore trailing slashes after the first character.
    let mut len1 = p1.len();
    let mut len2 = p2.len();
    while len1 > 1 && p1[len1 - 1] == '/' {
        len1 -= 1;
    }
    while len2 > 1 && p2[len2 - 1] == '/' {
        len2 -= 1;
    }

    // Start walking
    let mut idx1 = 0;
    let mut idx2 = 0;
    while idx1 < len1 && idx2 < len2 {
        let c1 = p1[idx1];
        let c2 = p2[idx2];

        // If the characters are different, the strings are not equivalent.
        if c1 != c2 {
            break;
        }

        idx1 += 1;
        idx2 += 1;

        // If the character was a slash, walk forwards until we hit the end of the string, or a
        // non-slash. Note the first condition is invariant within the loop.
        while c1 == '/' && p1.get(idx1) == Some(&'/') {
            idx1 += 1;
        }
        while c2 == '/' && p2.get(idx2) == Some(&'/') {
            idx2 += 1;
        }
    }

    // We matched if we consumed all of the characters in both strings.
    idx1 == len1 && idx2 == len2
}

pub fn path_is_valid(path: &wstr, working_directory: &wstr) -> bool {
    // Some special paths are always valid.
    if path.is_empty() {
        false
    } else if [L!("."), L!("./")].contains(&path) {
        true
    } else if [L!(".."), L!("../")].contains(&path) {
        !working_directory.is_empty() && working_directory != L!("/")
    } else if path.chars().next() != Some('/') {
        // Prepend the working directory. Note that we know path is not empty here.
        let mut tmp = working_directory.to_owned();
        tmp.push_utfstr(path);
        waccess(&tmp, AccessFlags::F_OK).is_ok()
    } else {
        // Simple check.
        waccess(path, AccessFlags::F_OK).is_ok()
    }
}

/// Returns whether the two paths refer to the same file.
pub fn paths_are_same_file(path1: &wstr, path2: &wstr) -> bool {
    if paths_are_equivalent(path1, path2) {
        return true;
    }

    match (wstat(path1), wstat(path2)) {
        (Ok(s1), Ok(s2)) => s1.ino() == s2.ino() && s1.dev() == s2.dev(),
        _ => false,
    }
}

/// If the given path looks like it's relative to the working directory, then prepend that working
/// directory. This operates on unescaped paths only (so a ~ means a literal ~).
pub fn path_apply_working_directory(path: &wstr, working_directory: &wstr) -> WString {
    if path.is_empty() || working_directory.is_empty() {
        return path.to_owned();
    }

    // We're going to make sure that if we want to prepend the wd, that the string has no leading
    // "/".
    let prepend_wd = path.char_at(0) != '/' && path.char_at(0) != HOME_DIRECTORY;

    if !prepend_wd {
        // No need to prepend the wd, so just return the path we were given.
        return path.to_owned();
    }

    // Remove up to one "./".
    let mut path_component = path.to_owned();
    if path_component.starts_with("./") {
        path_component.replace_range(0..2, L!(""));
    }

    // Removing leading /s.
    while path_component.starts_with("/") {
        path_component.replace_range(0..1, L!(""));
    }

    // Construct and return a new path.
    let mut new_path = working_directory.to_owned();
    append_path_component(&mut new_path, &path_component);
    new_path
}

/// The following type wraps up a user's "base" directories, corresponding (conceptually if not
/// actually) to XDG spec.
struct BaseDirectory {
    /// the path where we attempted to create the directory.
    path: WString,
    /// whether we actually created the directory if it didn't exist
    created: bool,
    /// whether the dir is remote
    remoteness: DirRemoteness,
    /// the error code if creating the directory failed, or 0 on success.
    err: Option<std::io::Error>,
    /// whether an XDG variable was used in resolving the directory.
    used_xdg: bool,
}

impl BaseDirectory {
    fn validated_path(&self) -> ValidatedPath<'_> {
        ValidatedPath {
            path: &self.path,
            ok: self.err.is_none(),
        }
    }
}

/// Attempt to get a base directory, creating it if necessary. If a variable named `xdg_var` is
/// set, use that directory; otherwise use the path `non_xdg_homepath` rooted in $HOME. Return the
/// result; see the base_directory_t fields.
#[cfg_attr(test, allow(unused_variables), allow(unreachable_code))]
fn make_base_directory(xdg_var: &wstr, non_xdg_homepath: &wstr) -> BaseDirectory {
    #[cfg(test)]
    // If running under `cargo test`, contain ourselves to the build directory and do not try to use
    // the actual $HOME or $XDG_XXX directories. This prevents the tests from failing and/or stops
    // the tests polluting the user's actual $HOME if a sandbox environment has not been set up.
    {
        use crate::common::BUILD_DIR;
        use fish_widestring::osstr2wcstring;
        use std::path::PathBuf;

        let mut build_dir = PathBuf::from(BUILD_DIR);
        build_dir.push("fish-test-home");

        let err = std::fs::create_dir_all(&build_dir).err();

        return BaseDirectory {
            path: osstr2wcstring(build_dir),
            created: false,
            remoteness: DirRemoteness::Unknown,
            used_xdg: false,
            err,
        };
    }

    // The vars we fetch must be exported. Allowing them to be universal doesn't make sense and
    // allowing that creates a lock inversion that deadlocks the shell since we're called before
    // uvars are available.
    let vars = EnvStack::globals();

    let mut path = WString::new();
    let used_xdg;
    if let Some(xdg_dir) = vars.getf_unless_empty(xdg_var, EnvMode::GLOBAL_EXPORTED) {
        path = xdg_dir.as_string() + L!("/fish");
        used_xdg = true;
    } else {
        if let Some(home) = vars.getf_unless_empty(L!("HOME"), EnvMode::GLOBAL_EXPORTED) {
            path = home.as_string() + non_xdg_homepath;
        }
        used_xdg = false;
    }

    enum Success {
        AlreadyExists,
        CreatedDir,
    }
    let result = {
        // `path` is in fish's POSIX domain (`/c/...`). `std::fs` (used by `create_dir`) calls the
        // Win32 API directly and needs a native path, unlike fish's libc/`nix` file helpers which
        // fishbowl shims to accept POSIX. Without this the config/data directory is created at the
        // wrong location (a leading `/` is treated as the current drive root), so later writes
        // (e.g. the universal-variable file) fail with "path not found". Identity off Windows, and
        // idempotent on already-native paths.
        #[cfg(windows)]
        let path = PathBuf::from(posix_rt::pathconv::posix_to_win(wcs2osstring(&path)));
        #[cfg(not(windows))]
        let path = PathBuf::from(wcs2osstring(&path));
        use std::io::ErrorKind::{AlreadyExists, NotFound};
        let mut recursive = false;
        loop {
            break match create_dir(&path, 0o700, recursive) {
                Ok(()) => Ok(Success::CreatedDir),
                Err(e) if e.kind() == AlreadyExists && path.is_dir() => Ok(Success::AlreadyExists),
                Err(e) if e.kind() == NotFound => {
                    recursive = true;
                    continue;
                }
                Err(e) => Err(e),
            };
        }
    };
    let remoteness = if result.is_err() {
        DirRemoteness::Unknown
    } else {
        path_remoteness(&path)
    };

    BaseDirectory {
        path,
        created: matches!(result, Ok(Success::CreatedDir)),
        remoteness,
        err: result.err(),
        used_xdg,
    }
}

// Like std::fs::create_dir_all, but new directories are created using the given mode (e.g. 0o700).
fn create_dir<P: AsRef<std::path::Path>>(
    path: P,
    mode: u32,
    recursive: bool,
) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::DirBuilderExt as _;
    #[cfg(windows)]
    use osfd_win::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(recursive)
        .mode(mode)
        .create(path.as_ref())
}

/// Return whether the given path is on a remote filesystem.
pub fn path_remoteness(path: &wstr) -> DirRemoteness {
    cfg_if! {
        // illumos doesn't have statfs and MNT_LOCAL doesn't work for statvfs
        // we _could_ use statvfs to match against known filesystems but that is fragile
        if #[cfg(target_os = "illumos")] {
            DirRemoteness::Unknown
        } else {
            let narrow = wcs2zstring(path);
            cfg_if! {
                if #[cfg(any(target_os = "linux", cygwin))] {
                    use nix::sys::statfs::statfs;
                    let Ok(buf) = statfs(narrow.as_c_str()) else {
                        return DirRemoteness::Unknown;
                    };
                    // Linux has constants for these like NFS_SUPER_MAGIC, SMB_SUPER_MAGIC, CIFS_MAGIC_NUMBER but
                    // these are in varying headers. Simply hard code them.
                    // Note that we treat FUSE filesystems as remote, which means we lock less on such filesystems.
                    // NOTE: The cast is necessary for 32-bit systems because of the 4-byte CIFS_MAGIC_NUMBER
                    match buf.filesystem_type().0 as usize  {
                        0x5346414F | // AFS_SUPER_MAGIC - Andrew File System
                        0x6B414653 | // AFS_FS_MAGIC - Kernel AFS and AuriStorFS
                        0x73757245 | // CODA_SUPER_MAGIC - Coda File System
                        0x47504653 | // GPFS - General Parallel File System
                        0x564c |     // NCP_SUPER_MAGIC - Novell NetWare
                        0x6969 |     // NFS_SUPER_MAGIC
                        0x7461636f | // OCFS2_SUPER_MAGIC - Oracle Cluster File System
                        0x61636673 | // ACFS - Oracle ACFS. Undocumented magic number.
                        0x517B |     // SMB_SUPER_MAGIC
                        0xFE534D42 | // SMB2_MAGIC_NUMBER
                        0xFF534D42 |  // CIFS_MAGIC_NUMBER
                        0x01021997 | // V9FS_MAGIC
                        0x19830326 | // fhgfs / BeeGFS. Undocumented magic number.
                        0x013111A7 | 0x013111A8 | // IBRIX. Undocumented.
                        0x65735546 | // FUSE_SUPER_MAGIC
                        0xA501FCF5 // VXFS_SUPER_MAGIC
                            => DirRemoteness::Remote,
                        _ => {
                            DirRemoteness::Unknown
                        }
                    }
                } else if #[cfg(target_os = "netbsd")] {
                    // NetBSD doesn't have statfs, but MNT_LOCAL works for statvfs.
                    use std::mem::MaybeUninit;
                    let mut buf = MaybeUninit::uninit();
                    if unsafe { libc::statvfs(narrow.as_ptr(), buf.as_mut_ptr()) } < 0 {
                        return DirRemoteness::Unknown;
                    }
                    let buf = unsafe { buf.assume_init() };
                    #[allow(clippy::useless_conversion)]
                    let flags = buf.f_flag as u64;
                    #[allow(clippy::unnecessary_cast)]
                    if flags & (libc::MNT_LOCAL as u64) != 0 {
                        DirRemoteness::Local
                    } else {
                        DirRemoteness::Remote
                    }
                } else {
                    let mut buf = std::mem::MaybeUninit::uninit();
                    if unsafe { libc::statfs(narrow.as_ptr(), buf.as_mut_ptr()) } < 0 {
                        return DirRemoteness::Unknown;
                    }
                    let buf = unsafe { buf.assume_init() };
                    // statfs::f_flags types differ.
                    #[allow(clippy::useless_conversion)]
                    let flags = buf.f_flags as u64;
                    #[allow(clippy::unnecessary_cast)]
                    if flags & (libc::MNT_LOCAL as u64) != 0 {
                        DirRemoteness::Local
                    } else {
                        DirRemoteness::Remote
                    }
                }
            }
        }
    }
}

static DATA_DIRECTORY: LazyLock<BaseDirectory> =
    LazyLock::new(|| make_base_directory(L!("XDG_DATA_HOME"), L!("/.local/share/fish")));

static CACHE_DIRECTORY: LazyLock<BaseDirectory> =
    LazyLock::new(|| make_base_directory(L!("XDG_CACHE_HOME"), L!("/.cache/fish")));

static CONFIG_DIRECTORY: LazyLock<BaseDirectory> = LazyLock::new(|| {
    let config_dir = make_base_directory(L!("XDG_CONFIG_HOME"), L!("/.config/fish"));
    if config_dir.created {
        // `std::fs` needs native paths on Windows; see `make_base_directory`. Translate the POSIX
        // config directory once so the subdirectory creation and the config.fish write below land
        // in the real location. Identity off Windows.
        #[cfg(windows)]
        let mut path =
            PathBuf::from(posix_rt::pathconv::posix_to_win(wcs2osstring(&config_dir.path)));
        #[cfg(not(windows))]
        let mut path = PathBuf::from(wcs2osstring(&config_dir.path));
        for basename in ["completions", "conf.d", "functions"] {
            path.push(basename);
            let _ = create_dir(&path, 0o700, false);
            path.pop();
        }
        path.push("config.fish");
        let _ = std::fs::write(
            path,
            br#"
if status is-interactive
    # Commands to run in interactive sessions can go here
end
"#
            .trim_ascii_start(),
        );
    }
    config_dir
});

/// Appends a path component, with a / if necessary.
pub fn append_path_component(path: &mut WString, component: &wstr) {
    if path.is_empty() || component.is_empty() {
        path.push_utfstr(component);
    } else {
        let path_len = path.len();
        let path_slash = path.char_at(path_len - 1) == '/';
        let comp_slash = component.as_char_slice()[0] == '/';
        if !path_slash && !comp_slash {
            // Need a slash
            path.push('/');
        } else if path_slash && comp_slash {
            // Too many slashes.
            path.pop();
        }
        path.push_utfstr(component);
    }
}

#[cfg(test)]
mod tests {
    use super::{path_apply_working_directory, path_make_canonical, paths_are_equivalent};
    use crate::prelude::*;

    #[test]
    fn test_path_make_canonical() {
        let mut path = L!("//foo//////bar/").to_owned();
        path_make_canonical(&mut path);
        assert_eq!(path, "/foo/bar");

        path = L!("/").to_owned();
        path_make_canonical(&mut path);
        assert_eq!(path, "/");
    }

    #[test]
    fn test_path() {
        let mut path = L!("//foo//////bar/").to_owned();
        path_make_canonical(&mut path);
        assert_eq!(&path, L!("/foo/bar"));

        path = L!("/").to_owned();
        path_make_canonical(&mut path);
        assert_eq!(&path, L!("/"));

        path = L!("/home/fishuser/").to_owned();
        path_make_canonical(&mut path);
        assert_eq!(&path, L!("/home/fishuser"));

        assert!(!paths_are_equivalent(L!("/foo/bar/baz"), L!("foo/bar/baz")));
        assert!(paths_are_equivalent(
            L!("///foo///bar/baz"),
            L!("/foo/bar////baz//")
        ));
        assert!(paths_are_equivalent(L!("/foo/bar/baz"), L!("/foo/bar/baz")));
        assert!(paths_are_equivalent(L!("/"), L!("/")));

        assert_eq!(
            path_apply_working_directory(L!("abc"), L!("/def/")),
            L!("/def/abc")
        );
        assert_eq!(
            path_apply_working_directory(L!("abc/"), L!("/def/")),
            L!("/def/abc/")
        );
        assert_eq!(
            path_apply_working_directory(L!("/abc/"), L!("/def/")),
            L!("/abc/")
        );
        assert_eq!(
            path_apply_working_directory(L!("/abc"), L!("/def/")),
            L!("/abc")
        );
        assert!(path_apply_working_directory(L!(""), L!("/def/")).is_empty());
        assert_eq!(path_apply_working_directory(L!("abc"), L!("")), L!("abc"));
    }
}
