//! 100-byte SQLite Format 3 database file header (`btreeInt.h:57-83`, `btree.c:3336-3576`).

use sqliters_types::{
    ErrorCode, Pgno, Result, SQLITE_DEFAULT_PAGE_SIZE, SQLITE_FILE_HEADER, SQLITE_MAX_PAGE_SIZE,
    SQLITE_MIN_PAGE_SIZE, SQLITE_VERSION_NUMBER, SqliteError, TextEncoding,
};

/// Size in bytes of the database file header on Page 1.
pub const DB_HEADER_SIZE: usize = 100;

/// Database auto-vacuum mode encoded in header bytes `[52..56]` and `[64..68]` (`btree.c:3232-3270`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutoVacuumMode {
    #[default]
    None = 0,
    Full = 1,
    Incremental = 2,
}

impl AutoVacuumMode {
    /// Derives the active auto-vacuum mode from `header` (`largest_root_btree_page` and
    /// `incremental_vacuum_mode`).
    #[inline]
    pub const fn from_header(header: &DatabaseHeader) -> Self {
        if header.largest_root_btree_page == 0 {
            Self::None
        } else if header.incremental_vacuum_mode != 0 {
            Self::Incremental
        } else {
            Self::Full
        }
    }

    /// Parses a `PRAGMA auto_vacuum` argument (`0`/`NONE`, `1`/`FULL`, `2`/`INCREMENTAL`).
    pub fn from_pragma_value(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if trimmed == "0" || trimmed.eq_ignore_ascii_case("none") {
            Some(Self::None)
        } else if trimmed == "1" || trimmed.eq_ignore_ascii_case("full") {
            Some(Self::Full)
        } else if trimmed == "2" || trimmed.eq_ignore_ascii_case("incremental") {
            Some(Self::Incremental)
        } else {
            None
        }
    }

    /// Integer code (`0`, `1`, or `2`) reported by `PRAGMA auto_vacuum`.
    #[inline]
    pub const fn as_int(self) -> i64 {
        self as i64
    }
}

/// Parsed representation of the 100-byte header at offset 0 of Page 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseHeader {
    pub page_size: u32,
    pub write_version: u8,
    pub read_version: u8,
    pub reserved_bytes: u8,
    pub change_counter: u32,
    pub database_size_pages: Pgno,
    pub first_freelist_trunk_page: Pgno,
    pub total_freelist_pages: u32,
    pub schema_cookie: u32,
    pub schema_format: u32,
    pub default_cache_size: i32,
    pub largest_root_btree_page: Pgno,
    /// The text encoding in force (1 = UTF-8, 2 = UTF-16le, 3 = UTF-16be); never 0 in memory.
    pub text_encoding: u32,
    /// `true` while bytes 56..59 of the file are (to be) zero: no table has been created yet,
    /// so the encoding is not recorded in the file and `PRAGMA encoding` may still choose it.
    /// C writes the field together with the schema format (offset 44) when the first table,
    /// view or virtual table is created (`sqlite3StartTable`, `build.c`); until then a new
    /// database carries 0 in both.
    pub text_encoding_unset: bool,
    /// The value of bytes 56..59 when the file holds one other than `text_encoding` (C reads
    /// `meta[BTREE_TEXT_ENCODING-1] & 3` and leaves the bytes as they are); 0 otherwise.
    pub text_encoding_stored: u32,
    pub user_version: i32,
    pub incremental_vacuum_mode: u32,
    pub application_id: i32,
    pub version_valid_for: u32,
    pub sqlite_version_number: u32,
}

impl Default for DatabaseHeader {
    fn default() -> Self {
        Self::new_with_page_size(SQLITE_DEFAULT_PAGE_SIZE)
    }
}

impl DatabaseHeader {
    pub const fn new_with_page_size(page_size: u32) -> Self {
        Self {
            page_size,
            write_version: 1,
            read_version: 1,
            reserved_bytes: 0,
            change_counter: 1,
            database_size_pages: 1,
            first_freelist_trunk_page: 0,
            total_freelist_pages: 0,
            schema_cookie: 0,
            // 0 until the first table is created (`OP_SetCookie BTREE_FILE_FORMAT`).
            schema_format: 0,
            default_cache_size: 0,
            largest_root_btree_page: 0,
            text_encoding: 1, // 1 = UTF-8
            text_encoding_unset: true,
            text_encoding_stored: 0,
            user_version: 0,
            incremental_vacuum_mode: 0,
            application_id: 0,
            version_valid_for: 1,
            sqlite_version_number: SQLITE_VERSION_NUMBER,
        }
    }

    /// Usable bytes per page (`page_size - reserved_bytes`).
    #[inline]
    pub const fn usable_size(&self) -> u32 {
        self.page_size - (self.reserved_bytes as u32)
    }

    /// Validated [`TextEncoding`] of this database (`UTF-8`, `UTF-16le`, or `UTF-16be`).
    #[inline]
    pub const fn encoding(&self) -> TextEncoding {
        match TextEncoding::from_header_u32(self.text_encoding) {
            Some(enc) => enc,
            None => TextEncoding::Utf8,
        }
    }

    /// `true` once a table, view or virtual table has ever been created in this database: the
    /// schema format (offset 44) and the text encoding (offset 56) are recorded in the file.
    #[inline]
    pub const fn file_format_is_set(&self) -> bool {
        self.schema_format != 0
    }

    /// `sqlite3StartTable`: the first table of a database stamps the schema format (4, or 1 under
    /// SQLITE_DBCONFIG_LEGACY_FILE_FORMAT) and the
    /// text encoding in force into the header (`OP_SetCookie BTREE_FILE_FORMAT` /
    /// `BTREE_TEXT_ENCODING`, emitted only while the file-format cookie is still 0).
    #[inline]
    pub fn set_file_format_for_first_table(&mut self, format: u32) {
        if self.schema_format == 0 {
            self.schema_format = format;
            self.text_encoding_unset = false;
        }
    }

    /// Validates whether `page_size` is a legal SQLite page size (power of 2 in `512..=65536`).
    #[inline]
    pub const fn is_valid_page_size(page_size: u32) -> bool {
        page_size >= SQLITE_MIN_PAGE_SIZE
            && page_size <= SQLITE_MAX_PAGE_SIZE
            && page_size.is_power_of_two()
    }

    /// Returns `Ok(())` when `page_size` is a legal page size, or `ErrorCode::Misuse` otherwise.
    #[inline]
    pub fn validate_page_size(page_size: u32) -> Result<()> {
        if !Self::is_valid_page_size(page_size) {
            return Err(SqliteError::new(
                ErrorCode::Misuse,
                format!("invalid page_size: {page_size}"),
            ));
        }
        Ok(())
    }

    /// Returns `true` when `write_version > 2`, which forces the connection into read-only mode
    /// while permitting reads when `read_version` is in `1..=2` (`BTS_READ_ONLY`, `btree.c:3356`).
    #[inline]
    pub const fn forces_readonly(&self) -> bool {
        self.write_version > 2
    }

    /// Returns `true` when `read_version == 2`, indicating WAL mode (`btree.c:3371`).
    #[inline]
    pub const fn is_wal(&self) -> bool {
        self.read_version == 2
    }

    /// Parses the 100-byte header from `buf[0..100]`, validating SQLite invariants (`lockBtree`).
    pub fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() < DB_HEADER_SIZE {
            return Err(SqliteError::new(
                ErrorCode::NotADb,
                "file is not a database",
            ));
        }
        if &buf[0..16] != SQLITE_FILE_HEADER {
            return Err(SqliteError::new(
                ErrorCode::NotADb,
                "file is not a database",
            ));
        }

        let raw_ps = u16::from_be_bytes([buf[16], buf[17]]);
        let page_size = if raw_ps == 1 {
            65_536
        } else {
            u32::from(raw_ps)
        };
        if !Self::is_valid_page_size(page_size) {
            return Err(SqliteError::new(
                ErrorCode::NotADb,
                "file is not a database",
            ));
        }

        let write_version = buf[18];
        let read_version = buf[19];
        // lockBtree: "if( page1[18]>2 ) BTS_READ_ONLY; if( page1[19]>2 ) goto
        // page1_init_failed;" (a version of 0 is accepted)
        if read_version > 2 {
            return Err(SqliteError::new(
                ErrorCode::NotADb,
                "file is not a database",
            ));
        }

        let reserved_bytes = buf[20];
        let usable = page_size - u32::from(reserved_bytes);
        if usable < 480 {
            return Err(SqliteError::new(
                ErrorCode::NotADb,
                "file is not a database",
            ));
        }

        // Payload fractions must be fixed at 64, 32, 32 since SQLite 3.6.0 (R-15465-20813).
        if buf[21] != 64 || buf[22] != 32 || buf[23] != 32 {
            return Err(SqliteError::new(
                ErrorCode::NotADb,
                "file is not a database",
            ));
        }

        let get_u32 = |off: usize| -> u32 {
            u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
        };
        let get_i32 = |off: usize| -> i32 {
            i32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
        };

        // sqlite3InitOne: "encoding = (u8)meta[BTREE_TEXT_ENCODING-1] & 3; if( encoding==0 )
        // encoding = SQLITE_UTF8;" (lockBtree does not look at the field)
        let text_encoding = get_u32(56);
        let enc = match text_encoding & 3 {
            2 => TextEncoding::Utf16Le,
            3 => TextEncoding::Utf16Be,
            _ => TextEncoding::Utf8,
        };
        let normalized_encoding = enc as u32;
        let text_encoding_stored =
            if text_encoding != 0 && text_encoding != normalized_encoding { text_encoding } else { 0 };

        Ok(Self {
            page_size,
            write_version,
            read_version,
            reserved_bytes,
            change_counter: get_u32(24),
            database_size_pages: get_u32(28),
            first_freelist_trunk_page: get_u32(32),
            total_freelist_pages: get_u32(36),
            schema_cookie: get_u32(40),
            schema_format: get_u32(44),
            default_cache_size: get_i32(48),
            largest_root_btree_page: get_u32(52),
            text_encoding: normalized_encoding,
            text_encoding_unset: text_encoding == 0,
            text_encoding_stored,
            user_version: get_i32(60),
            incremental_vacuum_mode: get_u32(64),
            application_id: get_i32(68),
            version_valid_for: get_u32(92),
            sqlite_version_number: get_u32(96),
        })
    }

    /// Writes this 100-byte header into `out[0..100]`.
    pub fn write_into(&self, out: &mut [u8]) {
        assert!(out.len() >= DB_HEADER_SIZE);
        out[0..16].copy_from_slice(SQLITE_FILE_HEADER);
        let raw_ps: u16 = if self.page_size == 65_536 {
            1
        } else {
            self.page_size as u16
        };
        out[16..18].copy_from_slice(&raw_ps.to_be_bytes());
        out[18] = self.write_version;
        out[19] = self.read_version;
        out[20] = self.reserved_bytes;
        out[21] = 64;
        out[22] = 32;
        out[23] = 32;
        out[24..28].copy_from_slice(&self.change_counter.to_be_bytes());
        out[28..32].copy_from_slice(&self.database_size_pages.to_be_bytes());
        out[32..36].copy_from_slice(&self.first_freelist_trunk_page.to_be_bytes());
        out[36..40].copy_from_slice(&self.total_freelist_pages.to_be_bytes());
        out[40..44].copy_from_slice(&self.schema_cookie.to_be_bytes());
        out[44..48].copy_from_slice(&self.schema_format.to_be_bytes());
        out[48..52].copy_from_slice(&self.default_cache_size.to_be_bytes());
        out[52..56].copy_from_slice(&self.largest_root_btree_page.to_be_bytes());
        let stored_encoding = if self.text_encoding_unset {
            0
        } else if self.text_encoding_stored != 0 {
            self.text_encoding_stored
        } else {
            self.text_encoding
        };
        out[56..60].copy_from_slice(&stored_encoding.to_be_bytes());
        out[60..64].copy_from_slice(&self.user_version.to_be_bytes());
        out[64..68].copy_from_slice(&self.incremental_vacuum_mode.to_be_bytes());
        out[68..72].copy_from_slice(&self.application_id.to_be_bytes());
        out[72..92].fill(0);
        out[92..96].copy_from_slice(&self.version_valid_for.to_be_bytes());
        out[96..100].copy_from_slice(&self.sqlite_version_number.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format3_header_version_validation_rules() {
        let mut raw = [0u8; DB_HEADER_SIZE];
        DatabaseHeader::default().write_into(&mut raw);

        // (1, 1), (2, 2), (1, 2), (2, 1) are all valid and writable (`!forces_readonly()`).
        for (wv, rv) in [(1u8, 1u8), (2, 2), (1, 2), (2, 1)] {
            raw[18] = wv;
            raw[19] = rv;
            let parsed = DatabaseHeader::parse(&raw).unwrap();
            assert_eq!(parsed.write_version, wv);
            assert_eq!(parsed.read_version, rv);
            assert!(!parsed.forces_readonly());
            assert_eq!(parsed.is_wal(), rv == 2);
        }

        // `write_version > 2` with `read_version` in `1..=2` parses validly and marks readonly (`btree.c:3356`).
        for (wv, rv) in [(3u8, 1u8), (3, 2), (255, 1), (255, 2)] {
            raw[18] = wv;
            raw[19] = rv;
            let parsed = DatabaseHeader::parse(&raw).unwrap();
            assert_eq!(parsed.write_version, wv);
            assert_eq!(parsed.read_version, rv);
            assert!(parsed.forces_readonly());
            assert_eq!(parsed.is_wal(), rv == 2);
        }

        // `read_version > 2` fails with `ErrorCode::NotADb` (btree.c:3359); a version of 0 is
        // accepted as lockBtree does.
        for (wv, rv) in [(1u8, 3u8), (2, 3), (3, 3), (0, 3)] {
            raw[18] = wv;
            raw[19] = rv;
            let err = DatabaseHeader::parse(&raw).unwrap_err();
            assert_eq!(err.code, ErrorCode::NotADb, "wv={wv}, rv={rv}");
        }
        for (wv, rv) in [(0u8, 0u8), (0, 1), (0, 2), (1, 0), (2, 0)] {
            raw[18] = wv;
            raw[19] = rv;
            DatabaseHeader::parse(&raw).unwrap_or_else(|e| panic!("wv={wv}, rv={rv}: {e:?}"));
        }

        // 64 KiB page size (`u16 = 1` at `@16..18`) roundtrips with WAL `(2, 2)`.
        let mut hdr64k = DatabaseHeader::new_with_page_size(65_536);
        hdr64k.write_version = 2;
        hdr64k.read_version = 2;
        hdr64k.write_into(&mut raw);
        assert_eq!(&raw[16..18], &1u16.to_be_bytes());
        let parsed64k = DatabaseHeader::parse(&raw).unwrap();
        assert_eq!(parsed64k.page_size, 65_536);
        assert!(parsed64k.is_wal());
        assert!(!parsed64k.forces_readonly());
    }

    #[test]
    fn test_auto_vacuum_mode_helpers_and_page_size_validation() {
        let mut hdr = DatabaseHeader::default();
        assert_eq!(AutoVacuumMode::from_header(&hdr), AutoVacuumMode::None);
        assert_eq!(AutoVacuumMode::None.as_int(), 0);

        hdr.largest_root_btree_page = 1;
        hdr.incremental_vacuum_mode = 0;
        assert_eq!(AutoVacuumMode::from_header(&hdr), AutoVacuumMode::Full);
        assert_eq!(AutoVacuumMode::Full.as_int(), 1);

        hdr.incremental_vacuum_mode = 1;
        assert_eq!(
            AutoVacuumMode::from_header(&hdr),
            AutoVacuumMode::Incremental
        );
        assert_eq!(AutoVacuumMode::Incremental.as_int(), 2);

        assert_eq!(
            AutoVacuumMode::from_pragma_value("0"),
            Some(AutoVacuumMode::None)
        );
        assert_eq!(
            AutoVacuumMode::from_pragma_value("NONE"),
            Some(AutoVacuumMode::None)
        );
        assert_eq!(
            AutoVacuumMode::from_pragma_value("1"),
            Some(AutoVacuumMode::Full)
        );
        assert_eq!(
            AutoVacuumMode::from_pragma_value("FuLl"),
            Some(AutoVacuumMode::Full)
        );
        assert_eq!(
            AutoVacuumMode::from_pragma_value("2"),
            Some(AutoVacuumMode::Incremental)
        );
        assert_eq!(
            AutoVacuumMode::from_pragma_value("incremental"),
            Some(AutoVacuumMode::Incremental)
        );
        assert_eq!(AutoVacuumMode::from_pragma_value("3"), None);
        assert_eq!(AutoVacuumMode::from_pragma_value("invalid"), None);

        for ps in [512, 1024, 2048, 4096, 8192, 16384, 32768, 65536] {
            DatabaseHeader::validate_page_size(ps).unwrap();
        }
        for bad in [0, 256, 513, 1000, 3072, 131_072] {
            assert_eq!(
                DatabaseHeader::validate_page_size(bad).unwrap_err().code,
                ErrorCode::Misuse
            );
        }
    }
}
