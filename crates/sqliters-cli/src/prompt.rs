//! The prompt strings of shell.c.in (3.54): `shellPromptAppDef()`, `prompt_string()`,
//! `prompt_filename()`, `prompt_hostname()`, `prompt_user()`, `nAnsiEscape()`,
//! `expand_prompt()` and the `shell_prompt_test()` SQL function (`shellExpandPrompt()`).
//!
//! `expand_prompt()` reads the shell state; an SQL function cannot reach the shell while a
//! statement runs, so the parts it needs live in a [`PromptEnv`] that the shell refreshes
//! before each statement and before each interactive prompt.

use std::sync::{Arc, Mutex};

use sqliters::core::qrf;

/// The shell state `expand_prompt()` uses.
#[derive(Clone, Default)]
pub struct PromptEnv {
    /// `p->azPrompt[]`: the prompts set by `.prompt`.
    pub prompts: [Option<String>; 2],
    /// `p->pAuxDb->zDbFilename` and `p->pAuxDb->mFlgs` (0x01: use it for the prompt).
    pub aux_filename: Option<String>,
    pub aux_m_flgs: u8,
    /// `p->bDelimitNonprint`: 0 here, as in a C shell without editline / readline.
    pub delimit_nonprint: bool,
    /// `p->db != 0`, `sqlite3_get_autocommit(p->db)`, `sqlite3_db_readonly(p->db, 0)` and
    /// `sqlite3_db_filename(p->db, 0)`.
    pub db_open: bool,
    pub autocommit: bool,
    pub readonly: i32,
    pub db_filename: Option<String>,
}

pub type SharedPromptEnv = Arc<Mutex<PromptEnv>>;

/// The environment changes `.prompt --hard-reset`, `--color` and `--no-color` make
/// (setenv()/unsetenv() in C; the process environment cannot be changed without `unsafe`, so
/// the shell keeps them here and consults them first).
static ENV_OVERRIDES: Mutex<Vec<(String, Option<String>)>> = Mutex::new(Vec::new());

/// setenv(NAME, VALUE) (`Some`) or unsetenv(NAME) (`None`) for the shell's own lookups.
pub fn set_env_override(name: &str, value: Option<&str>) {
    let mut o = ENV_OVERRIDES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    o.retain(|(n, _)| n != name);
    o.push((name.to_owned(), value.map(str::to_owned)));
}

/// getenv(NAME), after the shell's own changes.
fn getenv(name: &str) -> Option<String> {
    let o = ENV_OVERRIDES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, v)) = o.iter().find(|(n, _)| n == name) {
        return v.clone();
    }
    drop(o);
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

fn shell_no_color() -> bool {
    getenv("NO_COLOR").is_some()
}

/// `shellPromptAppDef(c)`.
pub fn shell_prompt_app_def(c: u8) -> String {
    match c {
        1 => if shell_no_color() {
            "/A-/v /f-> "
        } else {
            "/e[1;32m/A-/v /e[1;/x33/:36/;m/m/e[3m/;/f/;/e[0m-> "
        }
        .to_owned(),
        2 => if shell_no_color() { "/B/C-> " } else { "/B/e[1;/x33/:36/;m/C/e[0m-> " }.to_owned(),
        3 => "SQLITE_PS1".to_owned(),
        4 => "SQLITE_PS2".to_owned(),
        b'A' => "SQLite".to_owned(),
        b'V' => sqliters::SQLITE_VERSION.to_owned(),
        b'v' => {
            let v = sqliters::SQLITE_VERSION;
            match v.rfind('.') {
                Some(i) if i < 15 => v[..i].to_owned(),
                _ => v.to_owned(),
            }
        }
        _ => String::new(),
    }
}

/// `prompt_string(p, bContinue)`: the `.prompt` setting, else $SQLITE_PS1 / $SQLITE_PS2, else
/// the default.
pub fn prompt_string(env: &PromptEnv, b_continue: bool) -> String {
    let i = usize::from(b_continue);
    if let Some(p) = &env.prompts[i] {
        return p.clone();
    }
    if let Some(v) = getenv(&shell_prompt_app_def(3 + i as u8)) {
        return v;
    }
    shell_prompt_app_def(1 + i as u8)
}

/// `prompt_filename(p, zMemoryName)`.
fn prompt_filename(env: &PromptEnv, z_memory_name: Option<&str>) -> Option<String> {
    let mut z_fn = if env.aux_m_flgs & 0x01 != 0 {
        env.aux_filename.clone()
    } else if env.db_open {
        env.db_filename.clone()
    } else {
        None
    };
    if z_fn.as_deref().is_none_or(str::is_empty) {
        z_fn.clone_from(&env.aux_filename);
    }
    if z_fn.as_deref().is_none_or(|z| z.is_empty() || z == ":memory:") {
        return z_memory_name.map(str::to_owned);
    }
    z_fn
}

/// `prompt_hostname(bFull)`: gethostname(), up to the first "." unless `b_full`.
fn prompt_hostname(b_full: bool) -> String {
    let mut host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim_end_matches('\n').to_owned())
        .unwrap_or_else(|_| "?".to_owned());
    if !b_full && let Some(i) = host.find('.') {
        host.truncate(i);
    }
    host
}

/// `prompt_user()`: $USER, else $LOGNAME, else "?".
fn prompt_user() -> String {
    for var in ["USER", "LOGNAME"] {
        if let Some(v) = getenv(var).filter(|v| !v.is_empty()) {
            return v;
        }
    }
    "?".to_owned()
}

/// `nAnsiEscape(z)`: the bytes of the ANSI X3.64 escape sequences at the start of `z`.
fn n_ansi_escape(z: &[u8]) -> usize {
    let at = |k: usize| z.get(k).copied().unwrap_or(0);
    let mut i = 0;
    while at(i) == 0x1b && at(i + 1) == b'[' {
        let mut k = i + 2;
        while (0x30..=0x3f).contains(&at(k)) {
            k += 1;
        }
        while (0x20..=0x2f).contains(&at(k)) {
            k += 1;
        }
        if !(0x40..=0x7e).contains(&at(k)) {
            break;
        }
        i = k + 1;
    }
    i
}

/// The C library's strftime() on local time, for the conversions of the C locale.
fn c_strftime(fmt: &[u8]) -> Vec<u8> {
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const MONTHS: [&str; 12] = [
        "January", "February", "March", "April", "May", "June", "July", "August", "September",
        "October", "November", "December",
    ];
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let Some((year, mon, mday, hour, min, sec)) = sqliters::vfs::local_time_parts(now) else {
        return Vec::new();
    };
    // (day of the week and of the year from the civil date)
    let days_from_civil = |y: i64, m: i64, d: i64| -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    };
    let days = days_from_civil(i64::from(year), i64::from(mon), i64::from(mday));
    let wday = (days + 4).rem_euclid(7) as usize;
    let yday = days - days_from_civil(i64::from(year), 1, 1);
    let hour12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    let mut out = String::new();
    let mut i = 0;
    while i < fmt.len() {
        if fmt[i] != b'%' || i + 1 >= fmt.len() {
            out.push(fmt[i] as char);
            i += 1;
            continue;
        }
        let c = fmt[i + 1];
        i += 2;
        match c {
            b'a' => out.push_str(&DAYS[wday][..3]),
            b'A' => out.push_str(DAYS[wday]),
            b'b' | b'h' => out.push_str(&MONTHS[mon as usize - 1][..3]),
            b'B' => out.push_str(MONTHS[mon as usize - 1]),
            b'c' => out.push_str(&format!(
                "{} {} {mday:2} {hour:02}:{min:02}:{sec:02} {year}",
                &DAYS[wday][..3],
                &MONTHS[mon as usize - 1][..3]
            )),
            b'C' => out.push_str(&format!("{:02}", year.div_euclid(100))),
            b'd' => out.push_str(&format!("{mday:02}")),
            b'D' | b'x' => out.push_str(&format!("{mon:02}/{mday:02}/{:02}", year.rem_euclid(100))),
            b'e' => out.push_str(&format!("{mday:2}")),
            b'F' => out.push_str(&format!("{year}-{mon:02}-{mday:02}")),
            b'H' => out.push_str(&format!("{hour:02}")),
            b'I' => out.push_str(&format!("{hour12:02}")),
            b'j' => out.push_str(&format!("{:03}", yday + 1)),
            b'k' => out.push_str(&format!("{hour:2}")),
            b'l' => out.push_str(&format!("{hour12:2}")),
            b'm' => out.push_str(&format!("{mon:02}")),
            b'M' => out.push_str(&format!("{min:02}")),
            b'n' => out.push('\n'),
            b'p' => out.push_str(if hour < 12 { "AM" } else { "PM" }),
            b'P' => out.push_str(if hour < 12 { "am" } else { "pm" }),
            b'r' => out.push_str(&format!(
                "{hour12:02}:{min:02}:{sec:02} {}",
                if hour < 12 { "AM" } else { "PM" }
            )),
            b'R' => out.push_str(&format!("{hour:02}:{min:02}")),
            b's' => out.push_str(&now.to_string()),
            b'S' => out.push_str(&format!("{sec:02}")),
            b't' => out.push('\t'),
            b'T' | b'X' => out.push_str(&format!("{hour:02}:{min:02}:{sec:02}")),
            b'u' => out.push_str(&(if wday == 0 { 7 } else { wday }).to_string()),
            b'w' => out.push_str(&wday.to_string()),
            b'y' => out.push_str(&format!("{:02}", year.rem_euclid(100))),
            b'Y' => out.push_str(&year.to_string()),
            b'%' => out.push('%'),
            other => {
                out.push('%');
                out.push(other as char);
            }
        }
    }
    // (strftime() writes at most 198 bytes here: zBuf[200], size 199, NUL)
    let mut bytes = out.into_bytes();
    if bytes.len() > 198 {
        bytes.clear();
    }
    bytes
}

/// `expand_prompt(p, zPrior, zPrompt)`: the prompt with its "/" escapes expanded.
pub fn expand_prompt(env: &PromptEnv, z_prior: Option<&str>, z_prompt: &str) -> String {
    let z = z_prompt.as_bytes();
    let at = |k: usize| z.get(k).copied().unwrap_or(0);
    let mut out: Vec<u8> = Vec::new();
    let mut m_off: u32 = 0;
    let mut idx_space: Option<usize> = None;
    let mut i_date: Option<usize> = None;
    let mut pos = 0usize; // start of the text not yet copied (zPrompt)
    let mut i = 0usize; // offset from pos
    while at(pos + i) != 0 {
        if at(pos + i) != b'/' {
            i += 1;
            continue;
        }
        if i > 0 {
            if m_off == 0 {
                out.extend_from_slice(&z[pos..pos + i]);
            }
            pos += i;
            i = 0;
        }
        let c = at(pos + 1);
        if c == 0 {
            // (a "/" at the end is silently ignored)
            break;
        }
        if c == b'/' {
            // "//" maps into a single "/": the second one starts the next run of text
            pos += 1;
            i = 1;
            continue;
        }
        if (b'0'..=b'7').contains(&c) {
            let mut v = u32::from(c - b'0');
            i += 1;
            while i <= 2 && (b'0'..=b'7').contains(&at(pos + i + 1)) {
                i += 1;
                v = v * 8 + u32::from(at(pos + i) - b'0');
            }
            if m_off == 0 {
                out.push(v as u8);
            }
            pos += i + 1;
            i = 0;
            continue;
        }
        pos += 2;
        match c {
            b'e' => {
                if m_off == 0 {
                    out.push(0x1b);
                }
            }
            b'A' | b'V' | b'v' => {
                if m_off == 0 {
                    out.extend_from_slice(shell_prompt_app_def(c).as_bytes());
                }
            }
            b':' => m_off ^= 1,
            b';' => m_off >>= 1,
            b'x' => m_off = (m_off << 1) | u32::from(!env.db_open || env.autocommit),
            b'r' => m_off = (m_off << 1) | u32::from(!env.db_open || env.readonly == 0),
            b'm' => {
                m_off = (m_off << 1) | u32::from(env.db_open && prompt_filename(env, None).is_some());
            }
            b'f' | b'F' | b'~' => {
                if m_off == 0 {
                    let z_fn = prompt_filename(env, Some("memory")).unwrap_or_default();
                    let mut shown = z_fn.as_str();
                    if c == b'f' {
                        if let Some(k) = shown.rfind('/')
                            && k + 1 < shown.len()
                        {
                            shown = &shown[k + 1..];
                        }
                    } else if c == b'~'
                        && let Some(home) = getenv("HOME")
                    {
                        if home.len() < shown.len() && shown.as_bytes().starts_with(home.as_bytes()) {
                            out.push(b'~');
                            shown = &shown[home.len()..];
                        }
                    }
                    out.extend_from_slice(shown.as_bytes());
                }
            }
            b'h' | b'H' => {
                if m_off == 0 {
                    out.extend_from_slice(prompt_hostname(c == b'H').as_bytes());
                }
            }
            b'u' => {
                if m_off == 0 {
                    out.extend_from_slice(prompt_user().as_bytes());
                }
            }
            b'C' => {
                if m_off == 0
                    && let Some(prior) = z_prior
                {
                    let mut s = String::new();
                    crate::dotcmd::append_completion(&mut s, prior, 0x5);
                    out.extend_from_slice(s.as_bytes());
                }
            }
            b'B' => {
                if m_off == 0 {
                    idx_space = Some(out.len());
                }
            }
            b'D' => match i_date {
                None => i_date = Some(out.len()),
                Some(start) => {
                    if m_off == 0 {
                        let buf = c_strftime(&out[start..]);
                        out.truncate(start);
                        out.extend_from_slice(&buf);
                    }
                    i_date = None;
                }
            },
            _ => {
                // (an unknown escape is reported even in an unused branch)
                out.extend_from_slice(b"UNKNOWN(\"/");
                out.push(c);
                out.extend_from_slice(b"\")");
            }
        }
        i = 0;
    }
    if i > 0 && m_off == 0 {
        out.extend_from_slice(&z[pos..pos + i]);
    }

    // /B: in a continuation prompt, spaces that make it as wide as the main prompt
    if let Some(idx) = idx_space
        && z_prior.is_some_and(|p| !p.is_empty())
    {
        let other = expand_prompt(env, None, &prompt_string(env, false));
        let w_other = qrf::qrf_wcswidth(other.as_bytes());
        let w_this = qrf::qrf_wcswidth(&out);
        if w_other > w_this {
            let n_new = w_other - w_this;
            let idx = idx.min(out.len());
            out.splice(idx..idx, std::iter::repeat_n(b' ', n_new));
        }
    }

    // \001...\002 around each ANSI escape sequence (editline needs them)
    if env.delimit_nonprint && out.windows(2).any(|w| w == b"\x1b[") {
        let orig = std::mem::take(&mut out);
        let mut k = 0;
        while k < orig.len() {
            let n = if orig[k] == 0x1b { n_ansi_escape(&orig[k..]) } else { 0 };
            if n > 0 {
                out.push(1);
                out.extend_from_slice(&orig[k..k + n]);
                out.push(2);
                k += n;
            } else {
                out.push(orig[k]);
                k += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `shellExpandPrompt()`: the SQL function shell_prompt_test(PROMPT,PRIOR,FILENAME,FLAGS).
pub fn shell_expand_prompt(env: &PromptEnv, args: &[Option<String>], flags: i32) -> Option<String> {
    if args.is_empty() {
        return None;
    }
    let z_prior = args.get(1).cloned().flatten().filter(|s| !s.is_empty());
    let z_prompt = match &args[0] {
        Some(z) => z.clone(),
        None => prompt_string(env, z_prior.is_some()),
    };
    let mut env = env.clone();
    if let Some(Some(f)) = args.get(2) {
        env.aux_filename = Some(f.clone());
        env.aux_m_flgs |= 0x01;
    }
    if flags & 0x0001 != 0 {
        env.delimit_nonprint = true;
    } else if flags & 0x0002 != 0 {
        env.delimit_nonprint = false;
    }
    Some(expand_prompt(&env, z_prior.as_deref(), &z_prompt))
}
