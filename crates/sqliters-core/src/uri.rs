//! `sqlite3ParseUri()` (main.c): the file name or URI an `sqlite3_open_v2()` / ATTACH names, its
//! `file:` query parameters and the VFS they select.

use std::path::Path;
use std::sync::Arc;
use sqliters_btree::Btree;
use sqliters_pager::{PagerOpenOptions};
use sqliters_types::{ErrorCode, Result, SqliteError};
use sqliters_vfs::{MemoryVfs, OpenFlags, Vfs};


/// Parsed target produced by [`parse_sqlite_uri`] (`sqlite3ParseUri` in `sqlite/src/main.c:3150-3355`).
#[derive(Clone)]
pub(crate) struct ParsedOpenTarget {
    pub path: String,
    pub is_memory: bool,
    pub is_private_temp: bool,
    pub readonly: bool,
    pub create_if_missing: bool,
    pub immutable: bool,
    pub readonly_shm: bool,
    pub enable_8_3_names: bool,
    /// `cache=shared` (true) / `cache=private` (false), main.c:3291-3296.
    pub cache_shared: Option<bool>,
    pub(crate) sqlite_memdb: bool,
    /// The `vfs=` name when it is not one of the library's own and not the VFS the caller
    /// opens with: `sqlite3ParseUri` finds it with `sqlite3_vfs_find` (main.c:3340-3347).
    pub(crate) registered_vfs: Option<Arc<dyn Vfs>>,
    /// The query parameters as sqlite3ParseUri leaves them after the file name (key, value),
    /// which `sqlite3_uri_parameter` and a VFS's xOpen of the main database see.
    pub(crate) uri_params: Vec<(String, String)>,
}

impl ParsedOpenTarget {
    pub(crate) fn named_vfs(&self, default: &Arc<dyn Vfs>) -> Arc<dyn Vfs> {
        if let Some(vfs) = &self.registered_vfs {
            Arc::clone(vfs)
        } else if self.sqlite_memdb && !default.is_sqlite_memdb() {
            MemoryVfs::for_sqlite_uri(&self.path, default.lock_geometry())
        } else {
            Arc::clone(default)
        }
    }

    pub(crate) fn open_named_btree(
        &self,
        vfs: Arc<dyn Vfs>,
        path: &Path,
        flags: OpenFlags,
        mut options: PagerOpenOptions,
        sharing: Option<&dyn Fn(&std::sync::Arc<sqliters_btree::SharedSlot>) -> bool>,
    ) -> Result<Btree> {
        options.immutable = self.immutable;
        options.readonly_shm = self.readonly_shm;
        options.enable_8_3_names = self.enable_8_3_names;
        sqliters_vfs::set_open_uri_params(self.uri_params.clone());
        let opened = match sharing {
            Some(already) => Btree::open_with_options_sharing(vfs, path, flags, options, already),
            None => Btree::open_with_options(vfs, Some(path), flags, options),
        };
        sqliters_vfs::set_open_uri_params(Vec::new());
        let mut btree = opened?;
        if self.immutable {
            btree.enter();
            btree.pager_mut().use_immutable_uri_snapshot();
            btree.leave();
        }
        Ok(btree)
    }
}

fn decode_uri_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            let b = (hi << 4) | lo;
            if b == 0 {
                // Embedded NUL (`%00`) truncates C string in `sqlite3ParseUri`
                break;
            }
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_uri_bool(v: &str) -> bool {
    let t = v.trim();
    if t.eq_ignore_ascii_case("true")
        || t.eq_ignore_ascii_case("yes")
        || t.eq_ignore_ascii_case("on")
    {
        return true;
    }
    if t.eq_ignore_ascii_case("false")
        || t.eq_ignore_ascii_case("no")
        || t.eq_ignore_ascii_case("off")
    {
        return false;
    }
    t.parse::<i64>().is_ok_and(|n| n != 0)
}

fn uri_query_pairs(query: &str) -> impl Iterator<Item = (String, String)> + '_ {
    query.split('&').filter_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        Some((decode_uri_component(key), decode_uri_component(value)))
    })
}

#[cfg(feature = "test-diagnostics")]
pub(crate) fn uri_selected_vfs_name(uri: &str) -> Option<String> {
    let path = uri.strip_prefix("file:")?.split('#').next()?;
    let (_, query) = path.split_once('?')?;
    uri_query_pairs(query)
        .filter_map(|(key, value)| (key == "vfs").then_some(value))
        .last()
}

/// Parses a filename or `file:` URI (`sqlite3ParseUri` in `sqlite/src/main.c:3150-3355`).
pub(crate) fn parse_sqlite_uri(
    z_file: &str,
    uri_enabled: bool,
    is_conn_readonly: bool,
    default_create: bool,
    custom_vfs_name: Option<&str>,
) -> Result<ParsedOpenTarget> {
    if z_file.is_empty() {
        return Ok(ParsedOpenTarget {
            path: String::new(),
            is_memory: false,
            is_private_temp: true,
            readonly: is_conn_readonly,
            create_if_missing: default_create && !is_conn_readonly,
            immutable: false,
            readonly_shm: false,
            enable_8_3_names: false,
            cache_shared: None,
            sqlite_memdb: false,
            registered_vfs: None,
            uri_params: Vec::new(),
        });
    }
    if z_file == ":memory:" {
        return Ok(ParsedOpenTarget {
            path: z_file.to_owned(),
            is_memory: true,
            is_private_temp: false,
            readonly: false,
            create_if_missing: true,
            immutable: false,
            readonly_shm: false,
            enable_8_3_names: false,
            cache_shared: None,
            sqlite_memdb: false,
            registered_vfs: None,
            uri_params: Vec::new(),
        });
    }
    if !uri_enabled || !z_file.starts_with("file:") {
        return Ok(ParsedOpenTarget {
            path: z_file.to_owned(),
            is_memory: false,
            is_private_temp: false,
            readonly: is_conn_readonly,
            create_if_missing: default_create && !is_conn_readonly,
            immutable: false,
            readonly_shm: false,
            enable_8_3_names: false,
            cache_shared: None,
            sqlite_memdb: false,
            registered_vfs: None,
            uri_params: Vec::new(),
        });
    }

    let rest = &z_file[5..];
    let before_frag = rest.split('#').next().unwrap_or("");
    #[cfg(feature = "uri-00-error")]
    {
        // main.c:3241-3270 (`SQLITE_ENABLE_URI_00_ERROR`): reject "%00" anywhere in the URI
        // path or query (before '#') with SQLITE_ERROR ("unexpected %00 in uri").
        let b = before_frag.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%'
                && i + 2 < b.len()
                && let (Some(hi), Some(lo)) = (hex_nibble(b[i + 1]), hex_nibble(b[i + 2]))
            {
                if ((hi << 4) | lo) == 0 {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "unexpected %00 in uri",
                    ));
                }
                i += 3;
                continue;
            }
            i += 1;
        }
    }
    let (raw_path_part, query_opt) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before_frag, None),
    };

    let raw_file_path = if let Some(after_slashes) = raw_path_part.strip_prefix("//") {
        let (auth, path_rem) = match after_slashes.find('/') {
            Some(idx) => (&after_slashes[..idx], &after_slashes[idx..]),
            None => (after_slashes, ""),
        };
        if !auth.is_empty() && !auth.eq_ignore_ascii_case("localhost") {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("invalid uri authority: {auth}"),
            ));
        }
        path_rem
    } else {
        raw_path_part
    };

    let mut readonly = is_conn_readonly;
    let mut create_if_missing = default_create && !is_conn_readonly;
    let mut mode_memory = false;
    let mut immutable = false;
    let mut readonly_shm = None;
    let mut enable_8_3_names = false;
    let mut cache_shared = None;
    let mut selected_vfs = None;

    if let Some(query) = query_opt {
        for (key, val) in uri_query_pairs(query) {
            match key.as_str() {
                "vfs" => selected_vfs = Some(val),
                "cache" => {
                    if val != "shared" && val != "private" {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            format!("no such cache mode: {val}"),
                        ));
                    }
                    cache_shared = Some(val == "shared");
                }
                "mode" => {
                    match val.as_str() {
                        "ro" => {
                            readonly = true;
                            create_if_missing = false;
                            mode_memory = false;
                        }
                        "rw" => {
                            if is_conn_readonly {
                                return Err(SqliteError::new(
                                    ErrorCode::Perm,
                                    "access mode not allowed: rw",
                                ));
                            }
                            readonly = false;
                            create_if_missing = false;
                            mode_memory = false;
                        }
                        "rwc" => {
                            // (sqlite3ParseUri: the mode may not exceed the open flags, so
                            // without SQLITE_OPEN_CREATE "rwc" is refused as well)
                            if is_conn_readonly || !default_create {
                                return Err(SqliteError::new(
                                    ErrorCode::Perm,
                                    "access mode not allowed: rwc",
                                ));
                            }
                            readonly = false;
                            create_if_missing = true;
                            mode_memory = false;
                        }
                        "memory" => {
                            mode_memory = true;
                            readonly = false;
                            create_if_missing = true;
                        }
                        _ => {
                            return Err(SqliteError::new(
                                ErrorCode::Error,
                                format!("no such access mode: {val}"),
                            ));
                        }
                    }
                }
                "immutable" => {
                    if parse_uri_bool(&val) {
                        immutable = true;
                        readonly = true;
                        create_if_missing = false;
                    }
                }
                "readonly_shm" => {
                    // sqlite3_uri_parameter returns the first matching parameter.
                    readonly_shm.get_or_insert_with(|| parse_uri_bool(&val));
                }
                // (sqlite3FileSuffix3 reads "8_3_names" only under SQLITE_ENABLE_8_3_NAMES)
                "8_3_names" if sqliters_pager::super_journal::ENABLE_8_3_NAMES => {
                    enable_8_3_names = parse_uri_bool(&val);
                }
                _ => {}
            }
        }
    }
    // main.c:3337-3347: `pVfs = sqlite3_vfs_find(zVfs); if( pVfs==0 ){ "no such vfs: %s" }`
    let mut registered_vfs = None;
    if let Some(name) = &selected_vfs
        && !matches!(name.as_str(), "unix" | "unix-none" | "unix-dotfile" | "unix-excl" | "memdb")
        && custom_vfs_name != Some(name.as_str())
    {
        registered_vfs = sqliters_vfs::vfs_find(Some(name));
        #[cfg(feature = "kvvfs")]
        if registered_vfs.is_none() && name == "kvvfs" {
            registered_vfs = Some(Arc::new(sqliters_vfs::kvvfs::KvVfs::new()));
        }
        if registered_vfs.is_none() {
            return Err(SqliteError::new(ErrorCode::Error, format!("no such vfs: {name}")));
        }
    }
    let sqlite_memdb = selected_vfs.as_deref() == Some("memdb");
    let uri_params = query_opt.map(c_uri_param_list).unwrap_or_default();

    if mode_memory {
        // (the name is the key of a shared in-memory database, btree.c:2640-2650)
        let name = decode_uri_component(raw_file_path);
        return Ok(ParsedOpenTarget {
            path: name,
            is_memory: true,
            is_private_temp: false,
            readonly: false,
            create_if_missing: true,
            immutable: false,
            readonly_shm: false,
            enable_8_3_names,
            cache_shared,
            sqlite_memdb,
            registered_vfs: registered_vfs.clone(),
            uri_params: uri_params.clone(),
        });
    }

    let decoded_path = decode_uri_component(raw_file_path);
    if decoded_path == ":memory:" {
        return Ok(ParsedOpenTarget {
            path: decoded_path,
            is_memory: true,
            is_private_temp: false,
            readonly: false,
            create_if_missing: true,
            immutable: false,
            readonly_shm: false,
            enable_8_3_names,
            cache_shared,
            sqlite_memdb,
            registered_vfs: registered_vfs.clone(),
            uri_params: uri_params.clone(),
        });
    }
    if decoded_path.is_empty() {
        return Ok(ParsedOpenTarget {
            path: String::new(),
            is_memory: false,
            is_private_temp: true,
            readonly,
            create_if_missing,
            immutable,
            readonly_shm: false,
            enable_8_3_names,
            cache_shared,
            sqlite_memdb,
            registered_vfs: registered_vfs.clone(),
            uri_params: uri_params.clone(),
        });
    }

    Ok(ParsedOpenTarget {
        path: decoded_path,
        is_memory: false,
        is_private_temp: false,
        readonly,
        create_if_missing,
        immutable,
        readonly_shm: readonly_shm.unwrap_or_default(),
        enable_8_3_names,
        cache_shared,
        sqlite_memdb,
        registered_vfs,
        uri_params,
    })
}

/// The key/value list sqlite3ParseUri builds from the query of a URI (`main.c`): '&' ends an
/// option, the first '=' ends its name, a parameter with an empty name is dropped, "%00" ends
/// the current name or value and %HH is decoded.
fn c_uri_param_list(query: &str) -> Vec<(String, String)> {
    let b = query.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut state = 1u8; // 1: option name, 2: option value
    let mut i = 0usize;
    while i < b.len() && b[i] != b'#' {
        let mut c = b[i];
        i += 1;
        if c == b'%'
            && i + 1 < b.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(b[i]), hex_nibble(b[i + 1]))
        {
            let octet = (hi << 4) | lo;
            i += 2;
            if octet == 0 {
                while i < b.len()
                    && b[i] != b'#'
                    && (state != 1 || (b[i] != b'=' && b[i] != b'&'))
                    && (state != 2 || b[i] != b'&')
                {
                    i += 1;
                }
                continue;
            }
            c = octet;
        } else if state == 1 && (c == b'&' || c == b'=') {
            if out.last().is_none_or(|&l| l == 0) {
                // an empty option name: the option is ignored altogether
                while i < b.len() && b[i] != b'#' && b[i - 1] != b'&' {
                    i += 1;
                }
                continue;
            }
            if c == b'&' {
                out.push(0);
            } else {
                state = 2;
            }
            c = 0;
        } else if state == 2 && c == b'&' {
            c = 0;
            state = 1;
        }
        out.push(c);
    }
    if state == 1 && out.last().is_some_and(|&l| l != 0) {
        out.push(0);
    }
    let parts: Vec<String> = out
        .split(|&x| x == 0)
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    let mut pairs = Vec::new();
    let mut it = parts.into_iter();
    while let Some(k) = it.next() {
        if k.is_empty() {
            break;
        }
        let v = it.next().unwrap_or_default();
        pairs.push((k, v));
    }
    pairs
}
