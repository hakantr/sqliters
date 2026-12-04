//! The scan cursor of a DELETE / UPDATE, moved the way C's VDBE program moves it.
//!
//! This engine reads the rows the access plan selects before it processes any of them (those
//! reads do not touch the page cache, see `sqliters_pager`'s side store). C's program is one
//! loop: the cursor advances (`OP_Next` or `OP_Prev`), the row is tested and — in a one-pass
//! statement — changed right there, through the same cursor. What the page cache does depends
//! on where that cursor is, so the statement executors replay its movements here: before a
//! row is processed the cursor is stepped to it, one advance per row the scan visits, and
//! after the last row it runs to the end of the scan.
//!
//! A statement that needs two passes (`ONEPASS_OFF`) runs the whole scan first through a read
//! cursor, which is closed when the write cursors are opened under the same cursor numbers
//! (`sqlite3OpenTableAndIndices`); each row is then found again with `OP_NotExists`.

use crate::ExecContext;
use crate::dml_c::{OnePass, ScanInfo, ScanShape};
use sqliters_btree::{IdxScan, VC_READ, VC_WRITE};
use sqliters_types::{DatabaseId, Pgno, Result};


