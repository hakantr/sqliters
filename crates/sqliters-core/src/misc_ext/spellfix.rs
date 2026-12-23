//! Port of `ext/misc/spellfix.c`: the `spellfix1` virtual table (fuzzy search of a vocabulary)
//! and the `spellfix1_translit()`, `spellfix1_editdist()`, `spellfix1_phonehash()`,
//! `spellfix1_scriptcode()` and `editdist3()` functions. testfixture loads it with
//! `load_static_extension db spellfix`.
//!
//! Names follow spellfix.c; the C function each item ports is named in its comment. The C
//! cursors keep prepared statements they step as they go; here the host context returns the
//! rows of a statement at once, so a cursor reads the shadow table when it is filtered.

use std::sync::{Arc, Mutex};

use crate::Connection;
use sqliters_types::{
    ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, VTabConflictMode, VTabConfigOption,
    VTabConstraintOp, VTabHostContext, VTabIndexInfo, VTabUpdateOperation, Value, VirtualCursor,
    VirtualTable, VirtualTableModule,
};

const CCLASS_SILENT: u8 = 0;
const CCLASS_VOWEL: u8 = 1;
const CCLASS_B: u8 = 2;
const CCLASS_Y: u8 = 9;
const CCLASS_DIGIT: u8 = 10;
const CCLASS_SPACE: u8 = 11;
const CCLASS_OTHER: u8 = 12;
const CCLASS_R: u8 = 7;
const CCLASS_L: u8 = 6;

/// `midClass[]` and `initClass[]`: the character class of non-initial and of initial ASCII
/// characters.
const MID_CLASS: [u8; 128] = [
    12, 12, 12, 12, 12, 12, 12, 12, 12, 11, 12, 12, 11, 11, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    11, 12, 12, 12, 12, 12, 12, 0, 12, 12, 12, 12, 12, 12, 12, 12,
    10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 12, 12, 12, 12, 12, 12,
    12, 1, 2, 3, 4, 1, 2, 3, 0, 1, 3, 3, 6, 8, 8, 1,
    2, 3, 7, 3, 4, 1, 2, 2, 3, 1, 3, 12, 12, 12, 12, 12,
    12, 1, 2, 3, 4, 1, 2, 3, 0, 1, 3, 3, 6, 8, 8, 1,
    2, 3, 7, 3, 4, 1, 2, 2, 3, 1, 3, 12, 12, 12, 12, 12,
];

const INIT_CLASS: [u8; 128] = [
    12, 12, 12, 12, 12, 12, 12, 12, 12, 11, 12, 12, 11, 11, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    11, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 12, 12, 12, 12, 12, 12,
    12, 1, 2, 3, 4, 1, 2, 3, 0, 1, 3, 3, 6, 8, 8, 1,
    2, 3, 7, 3, 4, 1, 2, 2, 3, 9, 3, 12, 12, 12, 12, 12,
    12, 1, 2, 3, 4, 1, 2, 3, 0, 1, 3, 3, 6, 8, 8, 1,
    2, 3, 7, 3, 4, 1, 2, 2, 3, 9, 3, 12, 12, 12, 12, 12,
];

/// `translit[]`: table of translations from unicode characters into ASCII.
const TRANSLIT: [(u16, [u8; 4]); 389] = [
    (0x00A0, [0x20, 0x00, 0x00, 0x00]),
    (0x00B5, [0x75, 0x00, 0x00, 0x00]),
    (0x00C0, [0x41, 0x00, 0x00, 0x00]),
    (0x00C1, [0x41, 0x00, 0x00, 0x00]),
    (0x00C2, [0x41, 0x00, 0x00, 0x00]),
    (0x00C3, [0x41, 0x00, 0x00, 0x00]),
    (0x00C4, [0x41, 0x65, 0x00, 0x00]),
    (0x00C5, [0x41, 0x61, 0x00, 0x00]),
    (0x00C6, [0x41, 0x45, 0x00, 0x00]),
    (0x00C7, [0x43, 0x00, 0x00, 0x00]),
    (0x00C8, [0x45, 0x00, 0x00, 0x00]),
    (0x00C9, [0x45, 0x00, 0x00, 0x00]),
    (0x00CA, [0x45, 0x00, 0x00, 0x00]),
    (0x00CB, [0x45, 0x00, 0x00, 0x00]),
    (0x00CC, [0x49, 0x00, 0x00, 0x00]),
    (0x00CD, [0x49, 0x00, 0x00, 0x00]),
    (0x00CE, [0x49, 0x00, 0x00, 0x00]),
    (0x00CF, [0x49, 0x00, 0x00, 0x00]),
    (0x00D0, [0x44, 0x00, 0x00, 0x00]),
    (0x00D1, [0x4E, 0x00, 0x00, 0x00]),
    (0x00D2, [0x4F, 0x00, 0x00, 0x00]),
    (0x00D3, [0x4F, 0x00, 0x00, 0x00]),
    (0x00D4, [0x4F, 0x00, 0x00, 0x00]),
    (0x00D5, [0x4F, 0x00, 0x00, 0x00]),
    (0x00D6, [0x4F, 0x65, 0x00, 0x00]),
    (0x00D7, [0x78, 0x00, 0x00, 0x00]),
    (0x00D8, [0x4F, 0x00, 0x00, 0x00]),
    (0x00D9, [0x55, 0x00, 0x00, 0x00]),
    (0x00DA, [0x55, 0x00, 0x00, 0x00]),
    (0x00DB, [0x55, 0x00, 0x00, 0x00]),
    (0x00DC, [0x55, 0x65, 0x00, 0x00]),
    (0x00DD, [0x59, 0x00, 0x00, 0x00]),
    (0x00DE, [0x54, 0x68, 0x00, 0x00]),
    (0x00DF, [0x73, 0x73, 0x00, 0x00]),
    (0x00E0, [0x61, 0x00, 0x00, 0x00]),
    (0x00E1, [0x61, 0x00, 0x00, 0x00]),
    (0x00E2, [0x61, 0x00, 0x00, 0x00]),
    (0x00E3, [0x61, 0x00, 0x00, 0x00]),
    (0x00E4, [0x61, 0x65, 0x00, 0x00]),
    (0x00E5, [0x61, 0x61, 0x00, 0x00]),
    (0x00E6, [0x61, 0x65, 0x00, 0x00]),
    (0x00E7, [0x63, 0x00, 0x00, 0x00]),
    (0x00E8, [0x65, 0x00, 0x00, 0x00]),
    (0x00E9, [0x65, 0x00, 0x00, 0x00]),
    (0x00EA, [0x65, 0x00, 0x00, 0x00]),
    (0x00EB, [0x65, 0x00, 0x00, 0x00]),
    (0x00EC, [0x69, 0x00, 0x00, 0x00]),
    (0x00ED, [0x69, 0x00, 0x00, 0x00]),
    (0x00EE, [0x69, 0x00, 0x00, 0x00]),
    (0x00EF, [0x69, 0x00, 0x00, 0x00]),
    (0x00F0, [0x64, 0x00, 0x00, 0x00]),
    (0x00F1, [0x6E, 0x00, 0x00, 0x00]),
    (0x00F2, [0x6F, 0x00, 0x00, 0x00]),
    (0x00F3, [0x6F, 0x00, 0x00, 0x00]),
    (0x00F4, [0x6F, 0x00, 0x00, 0x00]),
    (0x00F5, [0x6F, 0x00, 0x00, 0x00]),
    (0x00F6, [0x6F, 0x65, 0x00, 0x00]),
    (0x00F7, [0x3A, 0x00, 0x00, 0x00]),
    (0x00F8, [0x6F, 0x00, 0x00, 0x00]),
    (0x00F9, [0x75, 0x00, 0x00, 0x00]),
    (0x00FA, [0x75, 0x00, 0x00, 0x00]),
    (0x00FB, [0x75, 0x00, 0x00, 0x00]),
    (0x00FC, [0x75, 0x65, 0x00, 0x00]),
    (0x00FD, [0x79, 0x00, 0x00, 0x00]),
    (0x00FE, [0x74, 0x68, 0x00, 0x00]),
    (0x00FF, [0x79, 0x00, 0x00, 0x00]),
    (0x0100, [0x41, 0x00, 0x00, 0x00]),
    (0x0101, [0x61, 0x00, 0x00, 0x00]),
    (0x0102, [0x41, 0x00, 0x00, 0x00]),
    (0x0103, [0x61, 0x00, 0x00, 0x00]),
    (0x0104, [0x41, 0x00, 0x00, 0x00]),
    (0x0105, [0x61, 0x00, 0x00, 0x00]),
    (0x0106, [0x43, 0x00, 0x00, 0x00]),
    (0x0107, [0x63, 0x00, 0x00, 0x00]),
    (0x0108, [0x43, 0x68, 0x00, 0x00]),
    (0x0109, [0x63, 0x68, 0x00, 0x00]),
    (0x010A, [0x43, 0x00, 0x00, 0x00]),
    (0x010B, [0x63, 0x00, 0x00, 0x00]),
    (0x010C, [0x43, 0x00, 0x00, 0x00]),
    (0x010D, [0x63, 0x00, 0x00, 0x00]),
    (0x010E, [0x44, 0x00, 0x00, 0x00]),
    (0x010F, [0x64, 0x00, 0x00, 0x00]),
    (0x0110, [0x44, 0x00, 0x00, 0x00]),
    (0x0111, [0x64, 0x00, 0x00, 0x00]),
    (0x0112, [0x45, 0x00, 0x00, 0x00]),
    (0x0113, [0x65, 0x00, 0x00, 0x00]),
    (0x0114, [0x45, 0x00, 0x00, 0x00]),
    (0x0115, [0x65, 0x00, 0x00, 0x00]),
    (0x0116, [0x45, 0x00, 0x00, 0x00]),
    (0x0117, [0x65, 0x00, 0x00, 0x00]),
    (0x0118, [0x45, 0x00, 0x00, 0x00]),
    (0x0119, [0x65, 0x00, 0x00, 0x00]),
    (0x011A, [0x45, 0x00, 0x00, 0x00]),
    (0x011B, [0x65, 0x00, 0x00, 0x00]),
    (0x011C, [0x47, 0x68, 0x00, 0x00]),
    (0x011D, [0x67, 0x68, 0x00, 0x00]),
    (0x011E, [0x47, 0x00, 0x00, 0x00]),
    (0x011F, [0x67, 0x00, 0x00, 0x00]),
    (0x0120, [0x47, 0x00, 0x00, 0x00]),
    (0x0121, [0x67, 0x00, 0x00, 0x00]),
    (0x0122, [0x47, 0x00, 0x00, 0x00]),
    (0x0123, [0x67, 0x00, 0x00, 0x00]),
    (0x0124, [0x48, 0x68, 0x00, 0x00]),
    (0x0125, [0x68, 0x68, 0x00, 0x00]),
    (0x0126, [0x48, 0x00, 0x00, 0x00]),
    (0x0127, [0x68, 0x00, 0x00, 0x00]),
    (0x0128, [0x49, 0x00, 0x00, 0x00]),
    (0x0129, [0x69, 0x00, 0x00, 0x00]),
    (0x012A, [0x49, 0x00, 0x00, 0x00]),
    (0x012B, [0x69, 0x00, 0x00, 0x00]),
    (0x012C, [0x49, 0x00, 0x00, 0x00]),
    (0x012D, [0x69, 0x00, 0x00, 0x00]),
    (0x012E, [0x49, 0x00, 0x00, 0x00]),
    (0x012F, [0x69, 0x00, 0x00, 0x00]),
    (0x0130, [0x49, 0x00, 0x00, 0x00]),
    (0x0131, [0x69, 0x00, 0x00, 0x00]),
    (0x0132, [0x49, 0x4A, 0x00, 0x00]),
    (0x0133, [0x69, 0x6A, 0x00, 0x00]),
    (0x0134, [0x4A, 0x68, 0x00, 0x00]),
    (0x0135, [0x6A, 0x68, 0x00, 0x00]),
    (0x0136, [0x4B, 0x00, 0x00, 0x00]),
    (0x0137, [0x6B, 0x00, 0x00, 0x00]),
    (0x0138, [0x6B, 0x00, 0x00, 0x00]),
    (0x0139, [0x4C, 0x00, 0x00, 0x00]),
    (0x013A, [0x6C, 0x00, 0x00, 0x00]),
    (0x013B, [0x4C, 0x00, 0x00, 0x00]),
    (0x013C, [0x6C, 0x00, 0x00, 0x00]),
    (0x013D, [0x4C, 0x00, 0x00, 0x00]),
    (0x013E, [0x6C, 0x00, 0x00, 0x00]),
    (0x013F, [0x4C, 0x2E, 0x00, 0x00]),
    (0x0140, [0x6C, 0x2E, 0x00, 0x00]),
    (0x0141, [0x4C, 0x00, 0x00, 0x00]),
    (0x0142, [0x6C, 0x00, 0x00, 0x00]),
    (0x0143, [0x4E, 0x00, 0x00, 0x00]),
    (0x0144, [0x6E, 0x00, 0x00, 0x00]),
    (0x0145, [0x4E, 0x00, 0x00, 0x00]),
    (0x0146, [0x6E, 0x00, 0x00, 0x00]),
    (0x0147, [0x4E, 0x00, 0x00, 0x00]),
    (0x0148, [0x6E, 0x00, 0x00, 0x00]),
    (0x0149, [0x27, 0x6E, 0x00, 0x00]),
    (0x014A, [0x4E, 0x47, 0x00, 0x00]),
    (0x014B, [0x6E, 0x67, 0x00, 0x00]),
    (0x014C, [0x4F, 0x00, 0x00, 0x00]),
    (0x014D, [0x6F, 0x00, 0x00, 0x00]),
    (0x014E, [0x4F, 0x00, 0x00, 0x00]),
    (0x014F, [0x6F, 0x00, 0x00, 0x00]),
    (0x0150, [0x4F, 0x00, 0x00, 0x00]),
    (0x0151, [0x6F, 0x00, 0x00, 0x00]),
    (0x0152, [0x4F, 0x45, 0x00, 0x00]),
    (0x0153, [0x6F, 0x65, 0x00, 0x00]),
    (0x0154, [0x52, 0x00, 0x00, 0x00]),
    (0x0155, [0x72, 0x00, 0x00, 0x00]),
    (0x0156, [0x52, 0x00, 0x00, 0x00]),
    (0x0157, [0x72, 0x00, 0x00, 0x00]),
    (0x0158, [0x52, 0x00, 0x00, 0x00]),
    (0x0159, [0x72, 0x00, 0x00, 0x00]),
    (0x015A, [0x53, 0x00, 0x00, 0x00]),
    (0x015B, [0x73, 0x00, 0x00, 0x00]),
    (0x015C, [0x53, 0x68, 0x00, 0x00]),
    (0x015D, [0x73, 0x68, 0x00, 0x00]),
    (0x015E, [0x53, 0x00, 0x00, 0x00]),
    (0x015F, [0x73, 0x00, 0x00, 0x00]),
    (0x0160, [0x53, 0x00, 0x00, 0x00]),
    (0x0161, [0x73, 0x00, 0x00, 0x00]),
    (0x0162, [0x54, 0x00, 0x00, 0x00]),
    (0x0163, [0x74, 0x00, 0x00, 0x00]),
    (0x0164, [0x54, 0x00, 0x00, 0x00]),
    (0x0165, [0x74, 0x00, 0x00, 0x00]),
    (0x0166, [0x54, 0x00, 0x00, 0x00]),
    (0x0167, [0x74, 0x00, 0x00, 0x00]),
    (0x0168, [0x55, 0x00, 0x00, 0x00]),
    (0x0169, [0x75, 0x00, 0x00, 0x00]),
    (0x016A, [0x55, 0x00, 0x00, 0x00]),
    (0x016B, [0x75, 0x00, 0x00, 0x00]),
    (0x016C, [0x55, 0x00, 0x00, 0x00]),
    (0x016D, [0x75, 0x00, 0x00, 0x00]),
    (0x016E, [0x55, 0x00, 0x00, 0x00]),
    (0x016F, [0x75, 0x00, 0x00, 0x00]),
    (0x0170, [0x55, 0x00, 0x00, 0x00]),
    (0x0171, [0x75, 0x00, 0x00, 0x00]),
    (0x0172, [0x55, 0x00, 0x00, 0x00]),
    (0x0173, [0x75, 0x00, 0x00, 0x00]),
    (0x0174, [0x57, 0x00, 0x00, 0x00]),
    (0x0175, [0x77, 0x00, 0x00, 0x00]),
    (0x0176, [0x59, 0x00, 0x00, 0x00]),
    (0x0177, [0x79, 0x00, 0x00, 0x00]),
    (0x0178, [0x59, 0x00, 0x00, 0x00]),
    (0x0179, [0x5A, 0x00, 0x00, 0x00]),
    (0x017A, [0x7A, 0x00, 0x00, 0x00]),
    (0x017B, [0x5A, 0x00, 0x00, 0x00]),
    (0x017C, [0x7A, 0x00, 0x00, 0x00]),
    (0x017D, [0x5A, 0x00, 0x00, 0x00]),
    (0x017E, [0x7A, 0x00, 0x00, 0x00]),
    (0x017F, [0x73, 0x00, 0x00, 0x00]),
    (0x0192, [0x66, 0x00, 0x00, 0x00]),
    (0x0218, [0x53, 0x00, 0x00, 0x00]),
    (0x0219, [0x73, 0x00, 0x00, 0x00]),
    (0x021A, [0x54, 0x00, 0x00, 0x00]),
    (0x021B, [0x74, 0x00, 0x00, 0x00]),
    (0x0386, [0x41, 0x00, 0x00, 0x00]),
    (0x0388, [0x45, 0x00, 0x00, 0x00]),
    (0x0389, [0x49, 0x00, 0x00, 0x00]),
    (0x038A, [0x49, 0x00, 0x00, 0x00]),
    (0x038C, [0x4f, 0x00, 0x00, 0x00]),
    (0x038E, [0x59, 0x00, 0x00, 0x00]),
    (0x038F, [0x4f, 0x00, 0x00, 0x00]),
    (0x0390, [0x69, 0x00, 0x00, 0x00]),
    (0x0391, [0x41, 0x00, 0x00, 0x00]),
    (0x0392, [0x42, 0x00, 0x00, 0x00]),
    (0x0393, [0x47, 0x00, 0x00, 0x00]),
    (0x0394, [0x44, 0x00, 0x00, 0x00]),
    (0x0395, [0x45, 0x00, 0x00, 0x00]),
    (0x0396, [0x5a, 0x00, 0x00, 0x00]),
    (0x0397, [0x49, 0x00, 0x00, 0x00]),
    (0x0398, [0x54, 0x68, 0x00, 0x00]),
    (0x0399, [0x49, 0x00, 0x00, 0x00]),
    (0x039A, [0x4b, 0x00, 0x00, 0x00]),
    (0x039B, [0x4c, 0x00, 0x00, 0x00]),
    (0x039C, [0x4d, 0x00, 0x00, 0x00]),
    (0x039D, [0x4e, 0x00, 0x00, 0x00]),
    (0x039E, [0x58, 0x00, 0x00, 0x00]),
    (0x039F, [0x4f, 0x00, 0x00, 0x00]),
    (0x03A0, [0x50, 0x00, 0x00, 0x00]),
    (0x03A1, [0x52, 0x00, 0x00, 0x00]),
    (0x03A3, [0x53, 0x00, 0x00, 0x00]),
    (0x03A4, [0x54, 0x00, 0x00, 0x00]),
    (0x03A5, [0x59, 0x00, 0x00, 0x00]),
    (0x03A6, [0x46, 0x00, 0x00, 0x00]),
    (0x03A7, [0x43, 0x68, 0x00, 0x00]),
    (0x03A8, [0x50, 0x73, 0x00, 0x00]),
    (0x03A9, [0x4f, 0x00, 0x00, 0x00]),
    (0x03AA, [0x49, 0x00, 0x00, 0x00]),
    (0x03AB, [0x59, 0x00, 0x00, 0x00]),
    (0x03AC, [0x61, 0x00, 0x00, 0x00]),
    (0x03AD, [0x65, 0x00, 0x00, 0x00]),
    (0x03AE, [0x69, 0x00, 0x00, 0x00]),
    (0x03AF, [0x69, 0x00, 0x00, 0x00]),
    (0x03B1, [0x61, 0x00, 0x00, 0x00]),
    (0x03B2, [0x62, 0x00, 0x00, 0x00]),
    (0x03B3, [0x67, 0x00, 0x00, 0x00]),
    (0x03B4, [0x64, 0x00, 0x00, 0x00]),
    (0x03B5, [0x65, 0x00, 0x00, 0x00]),
    (0x03B6, [0x7a, 0x00, 0x00, 0x00]),
    (0x03B7, [0x69, 0x00, 0x00, 0x00]),
    (0x03B8, [0x74, 0x68, 0x00, 0x00]),
    (0x03B9, [0x69, 0x00, 0x00, 0x00]),
    (0x03BA, [0x6b, 0x00, 0x00, 0x00]),
    (0x03BB, [0x6c, 0x00, 0x00, 0x00]),
    (0x03BC, [0x6d, 0x00, 0x00, 0x00]),
    (0x03BD, [0x6e, 0x00, 0x00, 0x00]),
    (0x03BE, [0x78, 0x00, 0x00, 0x00]),
    (0x03BF, [0x6f, 0x00, 0x00, 0x00]),
    (0x03C0, [0x70, 0x00, 0x00, 0x00]),
    (0x03C1, [0x72, 0x00, 0x00, 0x00]),
    (0x03C3, [0x73, 0x00, 0x00, 0x00]),
    (0x03C4, [0x74, 0x00, 0x00, 0x00]),
    (0x03C5, [0x79, 0x00, 0x00, 0x00]),
    (0x03C6, [0x66, 0x00, 0x00, 0x00]),
    (0x03C7, [0x63, 0x68, 0x00, 0x00]),
    (0x03C8, [0x70, 0x73, 0x00, 0x00]),
    (0x03C9, [0x6f, 0x00, 0x00, 0x00]),
    (0x03CA, [0x69, 0x00, 0x00, 0x00]),
    (0x03CB, [0x79, 0x00, 0x00, 0x00]),
    (0x03CC, [0x6f, 0x00, 0x00, 0x00]),
    (0x03CD, [0x79, 0x00, 0x00, 0x00]),
    (0x03CE, [0x69, 0x00, 0x00, 0x00]),
    (0x0400, [0x45, 0x00, 0x00, 0x00]),
    (0x0401, [0x45, 0x00, 0x00, 0x00]),
    (0x0402, [0x44, 0x00, 0x00, 0x00]),
    (0x0403, [0x47, 0x00, 0x00, 0x00]),
    (0x0404, [0x45, 0x00, 0x00, 0x00]),
    (0x0405, [0x5a, 0x00, 0x00, 0x00]),
    (0x0406, [0x49, 0x00, 0x00, 0x00]),
    (0x0407, [0x49, 0x00, 0x00, 0x00]),
    (0x0408, [0x4a, 0x00, 0x00, 0x00]),
    (0x0409, [0x49, 0x00, 0x00, 0x00]),
    (0x040A, [0x4e, 0x00, 0x00, 0x00]),
    (0x040B, [0x44, 0x00, 0x00, 0x00]),
    (0x040C, [0x4b, 0x00, 0x00, 0x00]),
    (0x040D, [0x49, 0x00, 0x00, 0x00]),
    (0x040E, [0x55, 0x00, 0x00, 0x00]),
    (0x040F, [0x44, 0x00, 0x00, 0x00]),
    (0x0410, [0x41, 0x00, 0x00, 0x00]),
    (0x0411, [0x42, 0x00, 0x00, 0x00]),
    (0x0412, [0x56, 0x00, 0x00, 0x00]),
    (0x0413, [0x47, 0x00, 0x00, 0x00]),
    (0x0414, [0x44, 0x00, 0x00, 0x00]),
    (0x0415, [0x45, 0x00, 0x00, 0x00]),
    (0x0416, [0x5a, 0x68, 0x00, 0x00]),
    (0x0417, [0x5a, 0x00, 0x00, 0x00]),
    (0x0418, [0x49, 0x00, 0x00, 0x00]),
    (0x0419, [0x49, 0x00, 0x00, 0x00]),
    (0x041A, [0x4b, 0x00, 0x00, 0x00]),
    (0x041B, [0x4c, 0x00, 0x00, 0x00]),
    (0x041C, [0x4d, 0x00, 0x00, 0x00]),
    (0x041D, [0x4e, 0x00, 0x00, 0x00]),
    (0x041E, [0x4f, 0x00, 0x00, 0x00]),
    (0x041F, [0x50, 0x00, 0x00, 0x00]),
    (0x0420, [0x52, 0x00, 0x00, 0x00]),
    (0x0421, [0x53, 0x00, 0x00, 0x00]),
    (0x0422, [0x54, 0x00, 0x00, 0x00]),
    (0x0423, [0x55, 0x00, 0x00, 0x00]),
    (0x0424, [0x46, 0x00, 0x00, 0x00]),
    (0x0425, [0x4b, 0x68, 0x00, 0x00]),
    (0x0426, [0x54, 0x63, 0x00, 0x00]),
    (0x0427, [0x43, 0x68, 0x00, 0x00]),
    (0x0428, [0x53, 0x68, 0x00, 0x00]),
    (0x0429, [0x53, 0x68, 0x63, 0x68]),
    (0x042A, [0x61, 0x00, 0x00, 0x00]),
    (0x042B, [0x59, 0x00, 0x00, 0x00]),
    (0x042C, [0x59, 0x00, 0x00, 0x00]),
    (0x042D, [0x45, 0x00, 0x00, 0x00]),
    (0x042E, [0x49, 0x75, 0x00, 0x00]),
    (0x042F, [0x49, 0x61, 0x00, 0x00]),
    (0x0430, [0x61, 0x00, 0x00, 0x00]),
    (0x0431, [0x62, 0x00, 0x00, 0x00]),
    (0x0432, [0x76, 0x00, 0x00, 0x00]),
    (0x0433, [0x67, 0x00, 0x00, 0x00]),
    (0x0434, [0x64, 0x00, 0x00, 0x00]),
    (0x0435, [0x65, 0x00, 0x00, 0x00]),
    (0x0436, [0x7a, 0x68, 0x00, 0x00]),
    (0x0437, [0x7a, 0x00, 0x00, 0x00]),
    (0x0438, [0x69, 0x00, 0x00, 0x00]),
    (0x0439, [0x69, 0x00, 0x00, 0x00]),
    (0x043A, [0x6b, 0x00, 0x00, 0x00]),
    (0x043B, [0x6c, 0x00, 0x00, 0x00]),
    (0x043C, [0x6d, 0x00, 0x00, 0x00]),
    (0x043D, [0x6e, 0x00, 0x00, 0x00]),
    (0x043E, [0x6f, 0x00, 0x00, 0x00]),
    (0x043F, [0x70, 0x00, 0x00, 0x00]),
    (0x0440, [0x72, 0x00, 0x00, 0x00]),
    (0x0441, [0x73, 0x00, 0x00, 0x00]),
    (0x0442, [0x74, 0x00, 0x00, 0x00]),
    (0x0443, [0x75, 0x00, 0x00, 0x00]),
    (0x0444, [0x66, 0x00, 0x00, 0x00]),
    (0x0445, [0x6b, 0x68, 0x00, 0x00]),
    (0x0446, [0x74, 0x63, 0x00, 0x00]),
    (0x0447, [0x63, 0x68, 0x00, 0x00]),
    (0x0448, [0x73, 0x68, 0x00, 0x00]),
    (0x0449, [0x73, 0x68, 0x63, 0x68]),
    (0x044A, [0x61, 0x00, 0x00, 0x00]),
    (0x044B, [0x79, 0x00, 0x00, 0x00]),
    (0x044C, [0x79, 0x00, 0x00, 0x00]),
    (0x044D, [0x65, 0x00, 0x00, 0x00]),
    (0x044E, [0x69, 0x75, 0x00, 0x00]),
    (0x044F, [0x69, 0x61, 0x00, 0x00]),
    (0x0450, [0x65, 0x00, 0x00, 0x00]),
    (0x0451, [0x65, 0x00, 0x00, 0x00]),
    (0x0452, [0x64, 0x00, 0x00, 0x00]),
    (0x0453, [0x67, 0x00, 0x00, 0x00]),
    (0x0454, [0x65, 0x00, 0x00, 0x00]),
    (0x0455, [0x7a, 0x00, 0x00, 0x00]),
    (0x0456, [0x69, 0x00, 0x00, 0x00]),
    (0x0457, [0x69, 0x00, 0x00, 0x00]),
    (0x0458, [0x6a, 0x00, 0x00, 0x00]),
    (0x0459, [0x69, 0x00, 0x00, 0x00]),
    (0x045A, [0x6e, 0x00, 0x00, 0x00]),
    (0x045B, [0x64, 0x00, 0x00, 0x00]),
    (0x045C, [0x6b, 0x00, 0x00, 0x00]),
    (0x045D, [0x69, 0x00, 0x00, 0x00]),
    (0x045E, [0x75, 0x00, 0x00, 0x00]),
    (0x045F, [0x64, 0x00, 0x00, 0x00]),
    (0x1E02, [0x42, 0x00, 0x00, 0x00]),
    (0x1E03, [0x62, 0x00, 0x00, 0x00]),
    (0x1E0A, [0x44, 0x00, 0x00, 0x00]),
    (0x1E0B, [0x64, 0x00, 0x00, 0x00]),
    (0x1E1E, [0x46, 0x00, 0x00, 0x00]),
    (0x1E1F, [0x66, 0x00, 0x00, 0x00]),
    (0x1E40, [0x4D, 0x00, 0x00, 0x00]),
    (0x1E41, [0x6D, 0x00, 0x00, 0x00]),
    (0x1E56, [0x50, 0x00, 0x00, 0x00]),
    (0x1E57, [0x70, 0x00, 0x00, 0x00]),
    (0x1E60, [0x53, 0x00, 0x00, 0x00]),
    (0x1E61, [0x73, 0x00, 0x00, 0x00]),
    (0x1E6A, [0x54, 0x00, 0x00, 0x00]),
    (0x1E6B, [0x74, 0x00, 0x00, 0x00]),
    (0x1E80, [0x57, 0x00, 0x00, 0x00]),
    (0x1E81, [0x77, 0x00, 0x00, 0x00]),
    (0x1E82, [0x57, 0x00, 0x00, 0x00]),
    (0x1E83, [0x77, 0x00, 0x00, 0x00]),
    (0x1E84, [0x57, 0x00, 0x00, 0x00]),
    (0x1E85, [0x77, 0x00, 0x00, 0x00]),
    (0x1EF2, [0x59, 0x00, 0x00, 0x00]),
    (0x1EF3, [0x79, 0x00, 0x00, 0x00]),
    (0xFB00, [0x66, 0x66, 0x00, 0x00]),
    (0xFB01, [0x66, 0x69, 0x00, 0x00]),
    (0xFB02, [0x66, 0x6C, 0x00, 0x00]),
    (0xFB05, [0x73, 0x74, 0x00, 0x00]),
    (0xFB06, [0x73, 0x74, 0x00, 0x00]),
];

/// `className[]`: maps a character class number to its symbol.
const CLASS_NAME: &[u8] = b".ABCDHLRMY9 ?";

/// `phoneticHash(zIn, nIn)`: a "phonetic hash" of a string of ASCII characters.
fn phonetic_hash(z_in_full: &[u8]) -> Vec<u8> {
    let mut z_in = z_in_full;
    let mut z_out: Vec<u8> = Vec::with_capacity(z_in.len() + 1);
    let mut c_prev: u8 = 0x77;
    let mut c_prev_x: u8 = 0x77;
    let mut a_class = &INIT_CLASS;
    if z_in.len() > 2 && matches!(z_in[0], b'g' | b'k') && z_in[1] == b'n' {
        z_in = &z_in[1..];
    }
    let n_in = z_in.len();
    for i in 0..n_in {
        let c = z_in[i];
        if i + 1 < n_in {
            if c == b'w' && z_in[i + 1] == b'r' {
                continue;
            }
            if c == b'd' && (z_in[i + 1] == b'j' || z_in[i + 1] == b'g') {
                continue;
            }
            if i + 2 < n_in && c == b't' && z_in[i + 1] == b'c' && z_in[i + 2] == b'h' {
                continue;
            }
        }
        let c = a_class[usize::from(c & 0x7f)];
        if c == CCLASS_SPACE {
            continue;
        }
        if c == CCLASS_OTHER && c_prev != CCLASS_DIGIT {
            continue;
        }
        a_class = &MID_CLASS;
        if c == CCLASS_VOWEL && (c_prev_x == CCLASS_R || c_prev_x == CCLASS_L) {
            continue; // No vowels beside L or R
        }
        if (c == CCLASS_R || c == CCLASS_L) && c_prev_x == CCLASS_VOWEL {
            z_out.pop(); // No vowels beside L or R
        }
        c_prev = c;
        if c == CCLASS_SILENT {
            continue;
        }
        c_prev_x = c;
        let c = CLASS_NAME[usize::from(c)];
        if z_out.last() != Some(&c) {
            z_out.push(c);
        }
    }
    z_out
}

/// `characterClass(cPrev, c)`
fn character_class(c_prev: u8, c: u8) -> u8 {
    if c_prev == 0 { INIT_CLASS[usize::from(c & 0x7f)] } else { MID_CLASS[usize::from(c & 0x7f)] }
}

/// `insertOrDeleteCost(cPrev, c, cNext)`
fn insert_or_delete_cost(c_prev: u8, c: u8, c_next: u8) -> i32 {
    let class_c = character_class(c_prev, c);
    if class_c == CCLASS_SILENT {
        // Insert or delete "silent" characters such as H or W
        return 1;
    }
    if c_prev == c {
        // Repeated characters, or miss a repeat
        return 10;
    }
    if class_c == CCLASS_VOWEL && (c_prev == b'r' || c_next == b'r') {
        return 20; // Insert a vowel before or after 'r'
    }
    let class_c_prev = character_class(c_prev, c_prev);
    if class_c == class_c_prev {
        if class_c == CCLASS_VOWEL {
            // Remove or add a new vowel to a vowel cluster
            return 15;
        }
        // Remove or add a consonant not in the same class
        return 50;
    }
    // any other character insertion or deletion
    100
}

/// `FINAL_INS_COST_DIV`: divide the insertion cost by this factor when appending to the end
/// of the word.
const FINAL_INS_COST_DIV: i32 = 4;

/// `substituteCost(cPrev, cFrom, cTo)`
fn substitute_cost(c_prev: u8, c_from: u8, c_to: u8) -> i32 {
    if c_from == c_to {
        return 0; // Exact match
    }
    if c_from == (c_to ^ 0x20) && c_to.is_ascii_alphabetic() {
        return 0; // differ only in case
    }
    let class_from = character_class(c_prev, c_from);
    let class_to = character_class(c_prev, c_to);
    if class_from == class_to {
        return 40; // Same character class
    }
    if (CCLASS_B..=CCLASS_Y).contains(&class_from) && (CCLASS_B..=CCLASS_Y).contains(&class_to) {
        // Convert from one consonant to another, but in a different class
        return 75;
    }
    100 // Any other subsitution
}

/// `editdist1(zA, zB, pnMatch)`: the cost of transforming `zA` into `zB`, both pure ASCII
/// (NUL-terminated in C; `None` is a NULL pointer). If `zA` ends with '*' it is a prefix of
/// `zB` and extra characters on the end of `zB` cost little. Negative values are errors: -1 a
/// NULL input, -2 non-ASCII input, -3 no memory, -4 inputs too large.
fn editdist1(z_a: Option<&[u8]>, z_b: Option<&[u8]>, pn_match: Option<&mut i32>) -> i32 {
    let (Some(z_a), Some(z_b)) = (z_a, z_b) else { return -1 };
    // C strings: they end at the first NUL
    let cut = |z: &'_ [u8]| z.iter().position(|&b| b == 0).map_or(z.len(), |p| p);
    let (z_a, z_b) = (&z_a[..cut(z_a)], &z_b[..cut(z_b)]);
    let mut dc: u8 = 0;
    let mut n_match = 0i32;
    // Skip any common prefix
    let mut common = 0;
    while common < z_a.len() && common < z_b.len() && z_a[common] == z_b[common] {
        dc = z_a[common];
        common += 1;
        n_match += 1;
    }
    let (z_a, z_b) = (&z_a[common..], &z_b[common..]);
    let mut pn_match = pn_match;
    if let Some(p) = pn_match.as_deref_mut() {
        *p = n_match;
    }
    if z_a.is_empty() && z_b.is_empty() {
        return 0;
    }
    // Verify input strings and measure their lengths
    if z_a.iter().any(|&c| c & 0x80 != 0) {
        return -2;
    }
    let n_a = z_a.len();
    if n_a >= 100_000 {
        return -4;
    }
    if z_b.iter().any(|&c| c & 0x80 != 0) {
        return -2;
    }
    let n_b = z_b.len();
    if n_b >= 100_000 {
        return -4;
    }
    let at = |z: &[u8], i: usize| z.get(i).copied().unwrap_or(0);
    // Special processing if either string is empty
    if n_a == 0 {
        let mut c_b_prev = dc;
        let mut res = 0;
        for x_b in 0..n_b {
            let c_b = z_b[x_b];
            res += insert_or_delete_cost(c_b_prev, c_b, at(z_b, x_b + 1)) / FINAL_INS_COST_DIV;
            c_b_prev = c_b;
        }
        return res;
    }
    if n_b == 0 {
        let mut c_a_prev = dc;
        let mut res = 0;
        for x_a in 0..n_a {
            let c_a = z_a[x_a];
            res += insert_or_delete_cost(c_a_prev, c_a, at(z_a, x_a + 1));
            c_a_prev = c_a;
        }
        return res;
    }
    // A is a prefix of B
    if z_a[0] == b'*' && n_a == 1 {
        return 0;
    }
    // Allocate and initialize the Wagner matrix
    let mut m = vec![0i32; n_b + 1];
    let mut cx = vec![0u8; n_b + 1];
    // Compute the Wagner edit distance
    m[0] = 0;
    cx[0] = dc;
    let mut c_b_prev = dc;
    for x_b in 1..=n_b {
        let c_b_next = at(z_b, x_b);
        let c_b = z_b[x_b - 1];
        cx[x_b] = c_b;
        m[x_b] = m[x_b - 1] + insert_or_delete_cost(c_b_prev, c_b, c_b_next);
        c_b_prev = c_b;
    }
    let mut c_a_prev = dc;
    let mut c_a = 0u8;
    for x_a in 1..=n_a {
        let last_a = x_a == n_a;
        c_a = z_a[x_a - 1];
        let c_a_next = at(z_a, x_a);
        if c_a == b'*' && last_a {
            break;
        }
        let mut d = m[0];
        m[0] = d + insert_or_delete_cost(c_a_prev, c_a, c_a_next);
        for x_b in 1..=n_b {
            let c_b = z_b[x_b - 1];
            let c_b_next = at(z_b, x_b);
            // Cost to insert cB
            let mut ins_cost = insert_or_delete_cost(cx[x_b - 1], c_b, c_b_next);
            if last_a {
                ins_cost /= FINAL_INS_COST_DIV;
            }
            // Cost to delete cA
            let del_cost = insert_or_delete_cost(cx[x_b], c_a, c_b_next);
            // Cost to substitute cA->cB
            let sub_cost = substitute_cost(cx[x_b - 1], c_a, c_b);
            // Best cost
            let mut total_cost = ins_cost + m[x_b - 1];
            let mut ncx = c_b;
            if del_cost + m[x_b] < total_cost {
                total_cost = del_cost + m[x_b];
                ncx = c_a;
            }
            if sub_cost + d < total_cost {
                total_cost = sub_cost + d;
            }
            // Update the matrix
            d = m[x_b];
            m[x_b] = total_cost;
            cx[x_b] = ncx;
        }
        c_a_prev = c_a;
    }
    // Return the result
    if c_a == b'*' {
        let mut res = m[1];
        for x_b in 1..=n_b {
            if m[x_b] < res {
                res = m[x_b];
                if let Some(p) = pn_match.as_deref_mut() {
                    *p = x_b as i32 + n_match;
                }
            }
        }
        res
    } else {
        // In the current implementation, pnMatch is always NULL if zA does not end in "*"
        m[n_b]
    }
}

// ---- Configurable cost unicode edit distance routines ----

/// `EditDist3Cost`: an entry in the edit cost table.
#[derive(Debug, Clone)]
struct EditDist3Cost {
    n_from: usize,
    n_to: usize,
    i_cost: u16,
    /// FROM string followed by TO string
    a: Vec<u8>,
}

/// `EditDist3Lang`: edit costs for a particular language ID.
#[derive(Debug, Clone)]
struct EditDist3Lang {
    i_lang: i32,
    i_ins_cost: i32,
    i_del_cost: i32,
    i_sub_cost: i32,
    /// `pCost`, sorted by increasing FROM.
    costs: Vec<EditDist3Cost>,
}

/// `editDist3Lang`: the default `EditDist3Lang` object, with default costs.
fn default_lang() -> EditDist3Lang {
    EditDist3Lang { i_lang: 0, i_ins_cost: 100, i_del_cost: 100, i_sub_cost: 150, costs: Vec::new() }
}

/// `EditDist3Config`: the complete configuration.
#[derive(Debug, Clone, Default)]
struct EditDist3Config {
    a: Vec<EditDist3Lang>,
}

type SharedConfig = Arc<Mutex<EditDist3Config>>;

/// `strncmp(a, b, n)` over byte strings that may hold NUL: stops at the first NUL like C.
fn strncmp(a: &[u8], b: &[u8], n: usize) -> i32 {
    for i in 0..n {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return i32::from(x) - i32::from(y);
        }
        if x == 0 {
            return 0;
        }
    }
    0
}

/// `editDist3CostCompare(pA, pB)`
fn edit_dist3_cost_compare(a: &EditDist3Cost, b: &EditDist3Cost) -> i32 {
    let n = a.n_from.min(b.n_from);
    let rc = strncmp(&a.a, &b.a, n);
    if rc == 0 { a.n_from as i32 - b.n_from as i32 } else { rc }
}

/// `editDist3CostMerge(pA, pB)` and `editDist3CostSort(pList)`: sort the linked list of costs
/// (in the order they were added at the head) into order of increasing FROM. The sort is
/// the C one so that costs that compare equal keep C's order.
fn edit_dist3_cost_sort(mut list: Vec<EditDist3Cost>) -> Vec<EditDist3Cost> {
    // A list is a Vec of cost indices; `list` is in insertion order and the C list is its
    // reverse (each new cost is put at the head).
    let costs = std::mem::take(&mut list);
    let merge = |a: Vec<usize>, b: Vec<usize>| -> Vec<usize> {
        let mut out = Vec::with_capacity(a.len() + b.len());
        let (mut ia, mut ib) = (0, 0);
        while ia < a.len() && ib < b.len() {
            if edit_dist3_cost_compare(&costs[a[ia]], &costs[b[ib]]) <= 0 {
                out.push(a[ia]);
                ia += 1;
            } else {
                out.push(b[ib]);
                ib += 1;
            }
        }
        out.extend_from_slice(&a[ia..]);
        out.extend_from_slice(&b[ib..]);
        out
    };
    let mut ap: Vec<Vec<usize>> = Vec::new();
    for idx in (0..costs.len()).rev() {
        let mut p = vec![idx];
        let mut i = 0;
        while i < ap.len() && !ap[i].is_empty() {
            p = merge(std::mem::take(&mut ap[i]), p);
            i += 1;
        }
        if i == ap.len() {
            ap.push(Vec::new());
        }
        ap[i] = p;
    }
    let mut p: Vec<usize> = Vec::new();
    for slot in ap {
        if !slot.is_empty() {
            p = merge(p, slot);
        }
    }
    p.into_iter().map(|i| costs[i].clone()).collect()
}

fn value_bytes(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Blob(b) => Some(b.clone()),
        other => Some(other.to_text_lossy().into_bytes()),
    }
}

/// `editDist3ConfigLoad(p, db, zTable)`: load all edit-distance weights from the rows of
/// `SELECT iLang, cFrom, cTo, iCost FROM "zTable" WHERE iLang>=0 ORDER BY iLang`.
fn edit_dist3_config_load(rows: &[Vec<Value>]) -> EditDist3Config {
    let mut new = EditDist3Config::default();
    let mut i_lang_prev: i64 = -9999;
    let mut have_lang = false;
    let mut pending: Vec<EditDist3Cost> = Vec::new();
    let flush = |new: &mut EditDist3Config, pending: &mut Vec<EditDist3Cost>| {
        if let Some(l) = new.a.last_mut() {
            l.costs = edit_dist3_cost_sort(std::mem::take(pending));
        }
    };
    for row in rows {
        let i_lang = row.first().map_or(0, |v| v.to_integer_lossy() as i32);
        let z_from = row.get(1).and_then(value_bytes);
        let z_to = row.get(2).and_then(value_bytes);
        let (n_from, n_to) = (z_from.as_ref().map_or(0, Vec::len), z_to.as_ref().map_or(0, Vec::len));
        let i_cost = row.get(3).map_or(0, |v| v.to_integer_lossy() as i32);
        if n_from > 100 || n_to > 100 {
            continue;
        }
        if i_cost < 0 {
            continue;
        }
        if i_cost >= 10000 {
            continue; // Costs above 10K are considered infinite
        }
        if !have_lang || i64::from(i_lang) != i_lang_prev {
            flush(&mut new, &mut pending);
            new.a.push(EditDist3Lang { i_lang, ..default_lang() });
            have_lang = true;
            i_lang_prev = i64::from(i_lang);
        }
        let from = z_from.unwrap_or_default();
        let to = z_to.unwrap_or_default();
        let l = new.a.last_mut().expect("language entry");
        if n_from == 1 && from[0] == b'?' && n_to == 0 {
            l.i_del_cost = i_cost;
        } else if n_from == 0 && n_to == 1 && to[0] == b'?' {
            l.i_ins_cost = i_cost;
        } else if n_from == 1 && n_to == 1 && from[0] == b'?' && to[0] == b'?' {
            l.i_sub_cost = i_cost;
        } else {
            let mut a = from;
            a.extend_from_slice(&to);
            pending.push(EditDist3Cost { n_from, n_to, i_cost: i_cost as u16, a });
        }
    }
    flush(&mut new, &mut pending);
    new
}

/// `utf8Len(c, N)`: the length in bytes of a utf-8 character, or N if it is smaller.
fn utf8_len(c: u8, n: usize) -> usize {
    let mut len = 1;
    if c > 0x7f {
        len = if c & 0xe0 == 0xc0 {
            2
        } else if c & 0xf0 == 0xe0 {
            3
        } else {
            4
        };
    }
    len.min(n)
}

/// `matchTo(p, z, n)`: true if the To side of the given cost matches the given string.
fn match_to(p: &EditDist3Cost, z: &[u8], n: usize) -> bool {
    let to = &p.a[p.n_from..];
    if to.first().copied().unwrap_or(0) != z.first().copied().unwrap_or(0) {
        return false;
    }
    if p.n_to > n {
        return false;
    }
    strncmp(to, z, p.n_to) == 0
}

/// `matchFrom(p, z, n)`: true if the From side of the given cost matches the given string.
fn match_from(p: &EditDist3Cost, z: &[u8]) -> bool {
    if p.n_from != 0 {
        if p.a[0] != z.first().copied().unwrap_or(0) {
            return false;
        }
        if strncmp(&p.a, z, p.n_from) != 0 {
            return false;
        }
    }
    true
}

/// `EditDist3From`: extra information about each character in the FROM string.
#[derive(Debug, Clone, Default)]
struct EditDist3From {
    n_byte: usize,
    /// `apSubst`, `apDel`: indices into the language's cost list
    ap_subst: Vec<usize>,
    ap_del: Vec<usize>,
}

/// `EditDist3FromString`: a precompiled FROM string.
#[derive(Debug, Clone)]
struct EditDist3FromString {
    z: Vec<u8>,
    n: usize,
    is_prefix: bool,
    a: Vec<EditDist3From>,
}

/// `editDist3FromStringNew(pLang, z, n)`
fn edit_dist3_from_string_new(lang: &EditDist3Lang, z_full: &[u8]) -> EditDist3FromString {
    let mut n = z_full.len();
    let mut z = z_full.to_vec();
    let mut is_prefix = false;
    let mut n_chars = n;
    if n > 0 && z[n - 1] == b'*' {
        is_prefix = true;
        n -= 1;
        n_chars = n;
        z.truncate(n);
    }
    let mut a = vec![EditDist3From::default(); n];
    for i in 0..n {
        a[i].n_byte = utf8_len(z_full[i], n - i);
        for (k, p) in lang.costs.iter().enumerate() {
            if i + p.n_from > n {
                continue;
            }
            if !match_from(p, &z_full[i..n]) {
                continue;
            }
            if p.n_to == 0 {
                a[i].ap_del.push(k);
            } else {
                a[i].ap_subst.push(k);
            }
        }
    }
    EditDist3FromString { z, n: n_chars, is_prefix, a }
}

/// `matchFromTo(pStr, n1, z2, n2)`: true if the next FROM character and the next TO
/// character are the same.
fn match_from_to(p: &EditDist3FromString, n1: usize, z2: &[u8]) -> bool {
    let b1 = p.a[n1].n_byte;
    if b1 > z2.len() {
        return false;
    }
    if p.z[n1] != z2[0] {
        return false;
    }
    strncmp(&p.z[n1..], z2, b1) == 0
}

/// `updateCost(m, i, j, iCost)`: update entry m[i] to the minimum of its value and m[j]+iCost.
fn update_cost(m: &mut [u32], i: usize, j: usize, cost: i32) {
    let b = m[j].wrapping_add(cost as u32);
    if b < m[i] {
        m[i] = b;
    }
}

/// `editDist3Core(pFrom, z2, n2, pLang, pnMatch)`: the edit distance between the FROM string
/// and `z2`. A negative number is an error: -1 out of memory, -2 too big.
fn edit_dist3_core(f: &EditDist3FromString, z2: &[u8], lang: &EditDist3Lang, pn_match: Option<&mut i32>) -> i32 {
    let n2 = z2.len();
    if n2 > 10000 {
        return -2;
    }
    if f.n > 10000 {
        return -2;
    }
    // allocate the Wagner matrix and the aTo[] array for the TO string
    let n = (f.n + 1) * (n2 + 1);
    let n = (n + 1) & !1;
    let mut m = vec![0u32; n];
    // Fill in the a1[] matrix for all characters of the TO string
    struct To {
        n_byte: usize,
        ap_ins: Vec<usize>,
    }
    let mut a2: Vec<To> = Vec::with_capacity(n2);
    for _ in 0..n2 {
        a2.push(To { n_byte: 0, ap_ins: Vec::new() });
    }
    for i2 in 0..n2 {
        a2[i2].n_byte = utf8_len(z2[i2], n2 - i2);
        for (k, p) in lang.costs.iter().enumerate() {
            if p.n_from > 0 {
                break;
            }
            if i2 + p.n_to > n2 {
                continue;
            }
            if (p.a.first().copied().unwrap_or(0) as i8) > (z2[i2] as i8) {
                break;
            }
            if !match_to(p, &z2[i2..], n2 - i2) {
                continue;
            }
            a2[i2].ap_ins.push(k);
        }
    }
    // Prepare to compute the minimum edit distance
    let sz_row = f.n + 1;
    for v in &mut m[..(n2 + 1) * sz_row] {
        *v = 0x0101_0101;
    }
    m[0] = 0;
    // First fill in the top-row of the matrix with FROM deletion costs
    let mut i1 = 0;
    while i1 < f.n {
        let b1 = f.a[i1].n_byte;
        update_cost(&mut m, i1 + b1, i1, lang.i_del_cost);
        for &k in &f.a[i1].ap_del {
            let p = &lang.costs[k];
            update_cost(&mut m, i1 + p.n_from, i1, i32::from(p.i_cost));
        }
        i1 += b1;
    }
    // Fill in all subsequent rows, top-to-bottom, left-to-right
    let mut i2 = 0;
    while i2 < n2 {
        let b2 = a2[i2].n_byte;
        let rx = sz_row * (i2 + b2); // Starting index for current row
        let rxp = sz_row * i2; // Starting index for previous row
        update_cost(&mut m, rx, rxp, lang.i_ins_cost);
        for &k in &a2[i2].ap_ins {
            let p = &lang.costs[k];
            update_cost(&mut m, sz_row * (i2 + p.n_to), rxp, i32::from(p.i_cost));
        }
        let mut i1 = 0;
        while i1 < f.n {
            let b1 = f.a[i1].n_byte;
            let cxp = rx + i1; // Index of cell immediately to the left
            let cx = cxp + b1; // Index of current cell
            let cxd = rxp + i1; // Index of cell to the left and one row above
            let cxu = cxd + b1; // Index of cell immediately above
            update_cost(&mut m, cx, cxp, lang.i_del_cost);
            for &k in &f.a[i1].ap_del {
                let p = &lang.costs[k];
                update_cost(&mut m, cxp + p.n_from, cxp, i32::from(p.i_cost));
            }
            update_cost(&mut m, cx, cxu, lang.i_ins_cost);
            if match_from_to(f, i1, &z2[i2..]) {
                update_cost(&mut m, cx, cxd, 0);
            }
            update_cost(&mut m, cx, cxd, lang.i_sub_cost);
            for &k in &f.a[i1].ap_subst {
                let p = &lang.costs[k];
                if match_to(p, &z2[i2..], n2 - i2) {
                    update_cost(&mut m, cxd + p.n_from + sz_row * p.n_to, cxd, i32::from(p.i_cost));
                }
            }
            i1 += b1;
        }
        i2 += b2;
    }
    // Return the result
    let mut res = m[sz_row * (n2 + 1) - 1] as i32;
    let mut n = n2;
    if f.is_prefix {
        for i2 in 1..=n2 {
            let b = m[sz_row * i2 - 1] as i32;
            if b <= res {
                res = b;
                n = i2 - 1;
            }
        }
    }
    if let Some(p) = pn_match {
        let n_extra = z2[..n].iter().filter(|&&c| c & 0xc0 == 0x80).count();
        *p = (n - n_extra) as i32;
    }
    res
}

/// `editDist3FindLang(pConfig, iLang)`
fn edit_dist3_find_lang(config: &EditDist3Config, i_lang: i32) -> EditDist3Lang {
    config.a.iter().find(|l| l.i_lang == i_lang).cloned().unwrap_or_else(default_lang)
}

// ---- transliteration ----

/// `utf8Read(z, n, pSize)`: the value of the first UTF-8 character in the string and its size.
fn utf8_read(z: &[u8]) -> (i32, usize) {
    const TRANS1: [u8; 64] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10,
        0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0x00, 0x01,
        0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x00, 0x01, 0x02,
        0x03, 0x04, 0x05, 0x06, 0x07, 0x00, 0x01, 0x02, 0x03, 0x00, 0x01, 0x00, 0x00,
    ];
    if z.is_empty() {
        return (0, 0);
    }
    // spellfix.c:1290-1306 (trunk 913cbd4): accumulate in u32 and clamp malformed >0x10ffff.
    let mut c = u32::from(z[0]);
    let mut i = 1;
    if c >= 0xc0 {
        c = u32::from(TRANS1[(c - 0xc0) as usize]);
        while i < z.len() && z[i] & 0xc0 == 0x80 {
            c = c.wrapping_shl(6).wrapping_add(u32::from(0x3f & z[i]));
            i += 1;
        }
        if c > 0x10ffff {
            c = 0xfffd;
        }
    }
    (c as i32, i)
}

/// `utf8Charlen(zIn, nIn)`: the number of characters in the utf-8 string.
fn utf8_charlen(z: &[u8]) -> i32 {
    let mut i = 0;
    let mut n_char = 0;
    while i < z.len() {
        let (_, sz) = utf8_read(&z[i..]);
        i += sz;
        n_char += 1;
    }
    n_char
}

/// The binary search of `transliterate()` and `translen_to_charlen()` in `translit[]`.
fn find_translit(c: i32) -> Option<&'static [u8; 4]> {
    let mut x_top = TRANSLIT.len() as i32 - 1;
    let mut x_btm = 0i32;
    while x_top >= x_btm {
        let x = (x_top + x_btm) / 2;
        let (from, to) = &TRANSLIT[x as usize];
        if i32::from(*from) == c {
            return Some(to);
        } else if i32::from(*from) > c {
            x_top = x - 1;
        } else {
            x_btm = x + 1;
        }
    }
    None
}

/// `transliterate(zIn, nIn)`: convert the UTF-8 input into pure ASCII.
fn transliterate(z_in: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(z_in.len() * 4 + 1);
    let mut rest = z_in;
    while !rest.is_empty() {
        let (c, sz) = utf8_read(rest);
        rest = &rest[sz..];
        if c <= 127 {
            out.push(c as u8);
        } else if let Some(to) = find_translit(c) {
            out.push(to[0]);
            if to[1] != 0 {
                out.push(to[1]);
                if to[2] != 0 {
                    out.push(to[2]);
                    if to[3] != 0 {
                        out.push(to[3]);
                    }
                }
            }
        } else {
            out.push(b'?');
        }
    }
    out
}

/// `translen_to_charlen(zIn, nIn, nTrans)`: the number of characters in the shortest prefix
/// of the input string that transliterates to an ASCII string nTrans bytes or longer.
fn translen_to_charlen(z_in: &[u8], n_trans: i32) -> i32 {
    let mut i = 0;
    let mut n_out = 0;
    let mut n_char = 0;
    while i < z_in.len() && n_out < n_trans {
        let (c, sz) = utf8_read(&z_in[i..]);
        i += sz;
        n_out += 1;
        if c >= 128 {
            if let Some(to) = find_translit(c) {
                if to[1] != 0 {
                    n_out += 1;
                    if to[2] != 0 {
                        n_out += 1;
                        if to[3] != 0 {
                            n_out += 1;
                        }
                    }
                }
            }
        }
        n_char += 1;
    }
    n_char
}

/// `scriptCodeSqlFunc()`
fn script_code(z_in: &[u8]) -> i64 {
    const SCRIPT_LATIN: i32 = 0x0001;
    const SCRIPT_CYRILLIC: i32 = 0x0002;
    const SCRIPT_GREEK: i32 = 0x0004;
    const SCRIPT_HEBREW: i32 = 0x0008;
    const SCRIPT_ARABIC: i32 = 0x0010;
    let mut script_mask = 0;
    let mut seen_digit = false;
    let mut rest = z_in;
    while !rest.is_empty() {
        let (c, sz) = utf8_read(rest);
        rest = &rest[sz..];
        if c < 0x02af {
            if c >= 0x80 || MID_CLASS[(c & 0x7f) as usize] < CCLASS_DIGIT {
                script_mask |= SCRIPT_LATIN;
            } else if (i32::from(b'0')..=i32::from(b'9')).contains(&c) {
                seen_digit = true;
            }
        } else if (0x0400..=0x04ff).contains(&c) {
            script_mask |= SCRIPT_CYRILLIC;
        } else if (0x0386..=0x03ce).contains(&c) {
            script_mask |= SCRIPT_GREEK;
        } else if (0x0590..=0x05ff).contains(&c) {
            script_mask |= SCRIPT_HEBREW;
        } else if (0x0600..=0x06ff).contains(&c) {
            script_mask |= SCRIPT_ARABIC;
        }
    }
    if script_mask == 0 && seen_digit {
        script_mask = SCRIPT_LATIN;
    }
    match script_mask {
        0 => 999,
        SCRIPT_LATIN => 215,
        SCRIPT_CYRILLIC => 220,
        SCRIPT_GREEK => 200,
        SCRIPT_HEBREW => 125,
        SCRIPT_ARABIC => 160,
        _ => 998,
    }
}

// ---- the SQL functions ----

fn text_arg(v: &RuntimeValue) -> Option<Vec<u8>> {
    value_bytes(&v.value)
}

fn nomem() -> SqliteError {
    SqliteError::new(ErrorCode::NoMem, "out of memory")
}

/// `spellfix1_translit`, `spellfix1_editdist`, `spellfix1_phonehash`, `spellfix1_scriptcode`
/// and `editdist3` (`spellfix1Register()`, `editDist3Install()`).
fn register_functions(db: &Connection) -> Result<()> {
    let det = FunctionFlags::DETERMINISTIC;
    // transliterateSqlFunc()
    db.create_scalar_function("spellfix1_translit", 1, det, |args| {
        let z = text_arg(&args[0]).unwrap_or_default();
        Ok(RuntimeValue::plain(Value::Text(String::from_utf8_lossy(&transliterate(&z)).into_owned())))
    })?;
    // editdistSqlFunc()
    db.create_scalar_function("spellfix1_editdist", 2, det, |args| {
        let (a, b) = (text_arg(&args[0]), text_arg(&args[1]));
        let res = editdist1(a.as_deref(), b.as_deref(), None);
        match res {
            -3 => Err(nomem()),
            -4 => Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big")),
            -2 => Err(SqliteError::new(ErrorCode::Error, "non-ASCII input to editdist()")),
            r if r < 0 => Err(SqliteError::new(ErrorCode::Error, "NULL input to editdist()")),
            r => Ok(RuntimeValue::plain(Value::Integer(i64::from(r)))),
        }
    })?;
    // phoneticHashSqlFunc()
    db.create_scalar_function("spellfix1_phonehash", 1, det, |args| {
        let Some(z) = text_arg(&args[0]) else { return Ok(RuntimeValue::null()) };
        Ok(RuntimeValue::plain(Value::Text(String::from_utf8_lossy(&phonetic_hash(&z)).into_owned())))
    })?;
    // scriptCodeSqlFunc()
    db.create_scalar_function("spellfix1_scriptcode", 1, det, |args| {
        let z = text_arg(&args[0]).unwrap_or_default();
        Ok(RuntimeValue::plain(Value::Integer(script_code(&z))))
    })?;
    // editDist3SqlFunc(): one configuration shared by the three arities
    let config: SharedConfig = Arc::new(Mutex::new(EditDist3Config::default()));
    for argc in [2usize, 3, 1] {
        let config = Arc::clone(&config);
        db.register_scoped_scalar_function("editdist3", argc as i32, det, move |args, sql| {
            if argc == 1 {
                let z_table = text_arg(&args[0]).map(|b| String::from_utf8_lossy(&b).into_owned());
                let Some(sql) = sql else { return Err(SqliteError::misuse("no SQL access here")) };
                // The new weights are loaded into a separate object and only replace the
                // content of the configuration after the load query has finished.
                let q = format!(
                    "SELECT iLang, cFrom, cTo, iCost FROM \"{}\" WHERE iLang>=0 ORDER BY iLang",
                    z_table.as_deref().unwrap_or("").replace('"', "\"\"")
                );
                let res = sql.run_one(&q)?;
                if let Some(e) = res.step_error {
                    return Err(e);
                }
                let rows: Vec<Vec<Value>> = res.rows.iter().map(|r| (0..res.column_count).map(|i| r.get(i).cloned().unwrap_or(Value::Null)).collect()).collect();
                *config.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = edit_dist3_config_load(&rows);
                return Ok(RuntimeValue::null());
            }
            let Some(z_a) = text_arg(&args[0]) else { return Err(nomem()) };
            let z_b = text_arg(&args[1]).unwrap_or_default();
            let i_lang = if argc == 3 { args[2].value.to_integer_lossy() as i32 } else { 0 };
            let lang = edit_dist3_find_lang(&config.lock().unwrap_or_else(std::sync::PoisonError::into_inner), i_lang);
            let from = edit_dist3_from_string_new(&lang, &z_a);
            match edit_dist3_core(&from, &z_b, &lang, None) {
                -1 => Err(nomem()),
                -2 => Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big")),
                d => Ok(RuntimeValue::plain(Value::Integer(i64::from(d)))),
            }
        })?;
    }
    Ok(())
}

/// `sqlite3_spellfix_init()` (`spellfix1Register()`): the functions and the `spellfix1` module.
pub fn register_spellfix(db: &Connection) -> Result<()> {
    register_functions(db)?;
    db.register_module(Arc::new(Spellfix1Module))
}

// ---- the spellfix1 virtual table ----

/// `SPELLFIX_MX_HASH`: maximum length of a phonehash used for querying the shadow table
const SPELLFIX_MX_HASH: usize = 32;

const SPELLFIX_COL_WORD: usize = 0;
const SPELLFIX_COL_RANK: usize = 1;
const SPELLFIX_COL_DISTANCE: i32 = 2;
const SPELLFIX_COL_LANGID: usize = 3;
const SPELLFIX_COL_SCORE: usize = 4;
const SPELLFIX_COL_MATCHLEN: usize = 5;
const SPELLFIX_COL_PHONEHASH: usize = 6;
const SPELLFIX_COL_TOP: usize = 7;
const SPELLFIX_COL_SCOPE: usize = 8;
const SPELLFIX_COL_SRCHCNT: usize = 9;
const SPELLFIX_COL_SOUNDSLIKE: usize = 10;
const SPELLFIX_COL_COMMAND: usize = 11;

const SPELLFIX_IDXNUM_MATCH: i32 = 0x01;
const SPELLFIX_IDXNUM_LANGID: i32 = 0x02;
const SPELLFIX_IDXNUM_TOP: i32 = 0x04;
const SPELLFIX_IDXNUM_SCOPE: i32 = 0x08;
const SPELLFIX_IDXNUM_DISTLT: i32 = 0x10;
const SPELLFIX_IDXNUM_DISTLE: i32 = 0x20;
const SPELLFIX_IDXNUM_ROWID: i32 = 0x40;
const SPELLFIX_IDXNUM_DIST: i32 = 0x10 | 0x20;

/// `sqlite3_mprintf("%w")`: the text with every `"` doubled.
fn fmt_w(s: &str) -> String {
    s.replace('"', "\"\"")
}

/// `sqlite3_mprintf("%Q")`
fn fmt_big_q(s: Option<&str>) -> String {
    match s {
        Some(s) => format!("'{}'", s.replace('\'', "''")),
        None => "NULL".to_owned(),
    }
}

/// The error of a `sqlite3_exec()` whose result code is all the module returns: its message
/// is not kept (`pVTab->zErrMsg` is not set), so the statement's is `sqlite3ErrStr(rc)`.
fn rc_only(e: SqliteError) -> SqliteError {
    SqliteError::with_extended(e.extended_code, e.code.as_str())
}

/// `spellfix1Dequote(zIn)`: remove leading and trailing whitespace and dequote.
fn spellfix1_dequote(z_in: &str) -> String {
    let z = z_in.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
    let z = z.trim_end_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
    let b = z.as_bytes();
    let Some(&c) = b.first() else { return String::new() };
    if c != b'\'' && c != b'"' {
        return z.to_owned();
    }
    let mut out = Vec::new();
    let mut i = 1;
    while i < b.len() {
        out.push(b[i]);
        if b[i] == c {
            if b.get(i + 1) == Some(&c) {
                i += 1;
            } else {
                out.pop();
                break;
            }
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `spellfix1` module.
#[derive(Debug, Clone, Copy, Default)]
pub struct Spellfix1Module;

/// `spellfix1_vtab`
struct Spellfix1Table {
    z_db_name: String,
    z_table_name: String,
    /// `zCostTable`: table holding edit-distance cost numbers
    z_cost_table: Option<String>,
    /// `pConfig3`: parsed edit distance costs
    config3: Arc<Mutex<Option<EditDist3Config>>>,
}

impl Spellfix1Module {
    /// `spellfix1Init(isCreate, ..)`
    fn init(ctx: &mut dyn VTabHostContext, args: &[String], is_create: bool) -> Result<Box<dyn VirtualTable>> {
        let z_db = ctx.db_name().to_owned();
        let z_table = ctx.table_name().to_owned();
        let _ = ctx.set_vtab_config(VTabConfigOption::Innocuous);
        ctx.declare_vtab(
            "CREATE TABLE x(word,rank,distance,langid, score, matchlen, phonehash HIDDEN, top HIDDEN, \
             scope HIDDEN, srchcnt HIDDEN, soundslike HIDDEN, command HIDDEN)",
        )?;
        if is_create {
            ctx.execute_sql(
                &format!(
                    "CREATE TABLE IF NOT EXISTS \"{}\".\"{}_vocab\"(\n  id INTEGER PRIMARY KEY,\n  rank INT,\n  \
                     langid INT,\n  word TEXT,\n  k1 TEXT,\n  k2 TEXT\n);\n",
                    fmt_w(&z_db),
                    fmt_w(&z_table)
                ),
                &[],
            )?;
            ctx.execute_sql(
                &format!(
                    "CREATE INDEX IF NOT EXISTS \"{}\".\"{}_vocab_index_langid_k2\" ON \"{}_vocab\"(langid,k2);",
                    fmt_w(&z_db),
                    fmt_w(&z_table),
                    fmt_w(&z_table)
                ),
                &[],
            )?;
        }
        let mut z_cost_table = None;
        for a in args {
            if a.starts_with("edit_cost_table=") && z_cost_table.is_none() {
                z_cost_table = Some(spellfix1_dequote(&a[16..]));
                continue;
            }
            return Err(SqliteError::new(ErrorCode::Error, format!("bad argument to spellfix1(): \"{a}\"")));
        }
        Ok(Box::new(Spellfix1Table {
            z_db_name: z_db,
            z_table_name: z_table,
            z_cost_table,
            config3: Arc::new(Mutex::new(None)),
        }))
    }
}

impl VirtualTableModule for Spellfix1Module {
    fn name(&self) -> &str {
        "spellfix1"
    }

    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Self::init(ctx, args, true)
    }

    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Self::init(ctx, args, false)
    }
}

impl VirtualTable for Spellfix1Table {
    /// `spellfix1BestIndex()`
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let mut i_plan = 0i32;
        let (mut i_lang, mut i_top, mut i_scope, mut i_dist, mut i_rowid) = (None, None, None, None, None);
        for (i, c) in info.constraints.iter().enumerate() {
            if !c.usable {
                continue;
            }
            // Terms of the form:  word MATCH $str
            if i_plan & SPELLFIX_IDXNUM_MATCH == 0 && c.i_column == SPELLFIX_COL_WORD as i32 && c.op == VTabConstraintOp::Match {
                i_plan |= SPELLFIX_IDXNUM_MATCH;
                info.constraint_usage[i].argv_index = 1;
                info.constraint_usage[i].omit = true;
            }
            // Terms of the form:  langid = $langid
            if i_plan & SPELLFIX_IDXNUM_LANGID == 0 && c.i_column == SPELLFIX_COL_LANGID as i32 && c.op == VTabConstraintOp::Eq {
                i_plan |= SPELLFIX_IDXNUM_LANGID;
                i_lang = Some(i);
            }
            // Terms of the form:  top = $top
            if i_plan & SPELLFIX_IDXNUM_TOP == 0 && c.i_column == SPELLFIX_COL_TOP as i32 && c.op == VTabConstraintOp::Eq {
                i_plan |= SPELLFIX_IDXNUM_TOP;
                i_top = Some(i);
            }
            // Terms of the form:  scope = $scope
            if i_plan & SPELLFIX_IDXNUM_SCOPE == 0 && c.i_column == SPELLFIX_COL_SCOPE as i32 && c.op == VTabConstraintOp::Eq {
                i_plan |= SPELLFIX_IDXNUM_SCOPE;
                i_scope = Some(i);
            }
            // Terms of the form:  distance < $dist or distance <= $dist
            if i_plan & SPELLFIX_IDXNUM_DIST == 0
                && c.i_column == SPELLFIX_COL_DISTANCE
                && matches!(c.op, VTabConstraintOp::Lt | VTabConstraintOp::Le)
            {
                i_plan |= if c.op == VTabConstraintOp::Lt { SPELLFIX_IDXNUM_DISTLT } else { SPELLFIX_IDXNUM_DISTLE };
                i_dist = Some(i);
            }
            // Terms of the form:  rowid = $rowid
            if i_plan & SPELLFIX_IDXNUM_ROWID == 0 && c.i_column < 0 && c.op == VTabConstraintOp::Eq {
                i_plan |= SPELLFIX_IDXNUM_ROWID;
                i_rowid = Some(i);
            }
        }
        if i_plan & SPELLFIX_IDXNUM_MATCH != 0 {
            let mut idx = 2;
            info.idx_num = i_plan;
            if info.order_by.len() == 1 && info.order_by[0].i_column == SPELLFIX_COL_SCORE as i32 && !info.order_by[0].desc {
                info.order_by_consumed = true; // Default order by iScore
            }
            for (flag, term) in [
                (SPELLFIX_IDXNUM_LANGID, i_lang),
                (SPELLFIX_IDXNUM_TOP, i_top),
                (SPELLFIX_IDXNUM_SCOPE, i_scope),
                (SPELLFIX_IDXNUM_DIST, i_dist),
            ] {
                if i_plan & flag != 0 {
                    let t = term.expect("term of a planned constraint");
                    info.constraint_usage[t].argv_index = idx;
                    idx += 1;
                    info.constraint_usage[t].omit = true;
                }
            }
            info.estimated_cost = 1e5;
        } else if i_plan & SPELLFIX_IDXNUM_ROWID != 0 {
            info.idx_num = SPELLFIX_IDXNUM_ROWID;
            let t = i_rowid.expect("rowid term");
            info.constraint_usage[t].argv_index = 1;
            info.constraint_usage[t].omit = true;
            info.estimated_cost = 5.0;
        } else {
            info.idx_num = 0;
            info.estimated_cost = 1e50;
        }
        Ok(())
    }

    /// `spellfix1Open()`
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(Spellfix1Cursor {
            z_db_name: self.z_db_name.clone(),
            z_table_name: self.z_table_name.clone(),
            z_cost_table: self.z_cost_table.clone(),
            config3: Arc::clone(&self.config3),
            z_pattern: None,
            idx_num: 0,
            n_row: 0,
            n_alloc: 0,
            i_row: 0,
            i_lang: 0,
            i_top: 0,
            i_scope: 0,
            n_search: 0,
            full_scan: None,
            a: Vec::new(),
        }))
    }

    fn has_rename(&self) -> bool {
        true
    }

    /// `spellfix1Rename()`
    fn rename(&mut self, ctx: &mut dyn VTabHostContext, z_new: &str) -> Result<()> {
        ctx.execute_sql(
            &format!(
                "ALTER TABLE \"{}\".\"{}_vocab\" RENAME TO \"{}_vocab\"",
                fmt_w(&self.z_db_name),
                fmt_w(&self.z_table_name),
                fmt_w(z_new)
            ),
            &[],
        ).map_err(rc_only)?;
        self.z_table_name = z_new.to_owned();
        Ok(())
    }

    /// `spellfix1Destroy()` (`spellfix1Uninit(1, ..)`)
    fn destroy(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        ctx.execute_sql(
            &format!("DROP TABLE IF EXISTS \"{}\".\"{}_vocab\"", fmt_w(&self.z_db_name), fmt_w(&self.z_table_name)),
            &[],
        ).map_err(rc_only)?;
        Ok(())
    }

    /// `spellfix1Update()`
    fn update(&mut self, ctx: &mut dyn VTabHostContext, op: VTabUpdateOperation) -> Result<Option<i64>> {
        let (argv0, argv1, values) = match op {
            VTabUpdateOperation::Delete { old_rowid } => {
                // A delete operation on the rowid given by argv[0]
                let rowid = old_rowid.to_integer_lossy();
                ctx.execute_sql(
                    &format!(
                        "DELETE FROM \"{}\".\"{}_vocab\"  WHERE id={rowid}",
                        fmt_w(&self.z_db_name),
                        fmt_w(&self.z_table_name)
                    ),
                    &[],
                ).map_err(rc_only)?;
                return Ok(Some(rowid));
            }
            VTabUpdateOperation::Insert { new_rowid, values } => (Value::Null, new_rowid.unwrap_or(Value::Null), values),
            VTabUpdateOperation::Update { old_rowid, new_rowid, values } => (old_rowid, new_rowid, values),
        };
        let val = |i: usize| values.get(i).cloned().unwrap_or(Value::Null);
        let z_word = value_bytes(&val(SPELLFIX_COL_WORD));
        let i_lang = val(SPELLFIX_COL_LANGID).to_integer_lossy() as i32;
        let mut i_rank = val(SPELLFIX_COL_RANK).to_integer_lossy() as i32;
        let z_soundslike = value_bytes(&val(SPELLFIX_COL_SOUNDSLIKE));
        // spellfix1GetConflict(): Note: Instead of "FAIL" - "ABORT".
        let z_conflict = match ctx.vtab_on_conflict() {
            VTabConflictMode::Rollback => "ROLLBACK",
            VTabConflictMode::Ignore => "IGNORE",
            VTabConflictMode::Fail | VTabConflictMode::Abort => "ABORT",
            VTabConflictMode::Replace => "REPLACE",
        };
        let Some(z_word) = z_word else {
            // Inserts of the form:  INSERT INTO table(command) VALUES('xyzzy'); cause zWord
            // to be NULL, so we look at the "command" column to see what special actions to
            // take
            let z_cmd = value_bytes(&val(SPELLFIX_COL_COMMAND)).map(|b| String::from_utf8_lossy(&b).into_owned());
            let Some(z_cmd) = z_cmd else {
                return Err(SqliteError::with_extended(
                    sqliters_types::error::extended::SQLITE_CONSTRAINT_NOTNULL,
                    format!("NOT NULL constraint failed: {}.word", self.z_table_name),
                ));
            };
            if z_cmd == "reset" {
                // Reset the  edit cost table (if there is one).
                *self.config3.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                return Ok(None);
            }
            if z_cmd.starts_with("edit_cost_table=") {
                *self.config3.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                let t = spellfix1_dequote(&z_cmd[16..]);
                self.z_cost_table = if t.is_empty() || t.eq_ignore_ascii_case("null") { None } else { Some(t) };
                return Ok(None);
            }
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("unknown value for {}.command: \"{}\"", self.z_table_name, fmt_w(&z_cmd)),
            ));
        };
        if i_rank < 1 {
            i_rank = 1;
        }
        let mut z_k1 = transliterate(z_soundslike.as_deref().unwrap_or(&z_word));
        let k1_len = z_k1.iter().position(|&c| c == 0).unwrap_or(z_k1.len());
        z_k1.truncate(k1_len);
        for c in &mut z_k1 {
            if c.is_ascii_uppercase() {
                *c += b'a' - b'A';
            }
        }
        let z_k2 = phonetic_hash(&z_k1);
        let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let (w, k1, k2) = (s(&z_word), s(&z_k1), s(&z_k2));
        let (db, tbl) = (fmt_w(&self.z_db_name), fmt_w(&self.z_table_name));
        let (qw, qk1, qk2) = (fmt_big_q(Some(&w)), fmt_big_q(Some(&k1)), fmt_big_q(Some(&k2)));
        if argv0.is_null() {
            if argv1.is_null() {
                ctx.execute_sql(
                    &format!(
                        "INSERT INTO \"{db}\".\"{tbl}_vocab\"(rank,langid,word,k1,k2) \
                         VALUES({i_rank},{i_lang},{qw},nullif({qk1},{qw}),{qk2})"
                    ),
                    &[],
                ).map_err(rc_only)?;
            } else {
                let new_rowid = argv1.to_integer_lossy();
                ctx.execute_sql(
                    &format!(
                        "INSERT OR {z_conflict} INTO \"{db}\".\"{tbl}_vocab\"(id,rank,langid,word,k1,k2) \
                         VALUES({new_rowid},{i_rank},{i_lang},{qw},nullif({qk1},{qw}),{qk2})"
                    ),
                    &[],
                ).map_err(rc_only)?;
            }
            Ok(Some(ctx.last_insert_rowid()))
        } else {
            let rowid = argv0.to_integer_lossy();
            let new_rowid = argv1.to_integer_lossy();
            ctx.execute_sql(
                &format!(
                    "UPDATE OR {z_conflict} \"{db}\".\"{tbl}_vocab\" SET id={new_rowid}, rank={i_rank}, langid={i_lang}, \
                     word={qw}, k1=nullif({qk1},{qw}), k2={qk2} WHERE id={rowid}"
                ),
                &[],
            ).map_err(rc_only)?;
            Ok(Some(new_rowid))
        }
    }
}

/// `struct spellfix1_row`
#[derive(Debug, Clone, Default)]
struct Spellfix1Row {
    i_rowid: i64,
    z_word: Vec<u8>,
    i_rank: i32,
    i_distance: i32,
    i_score: i32,
    /// `iMatchlen` (or -1)
    i_matchlen: i32,
    z_hash: Vec<u8>,
}

/// `spellfix1_cursor`
struct Spellfix1Cursor {
    z_db_name: String,
    z_table_name: String,
    z_cost_table: Option<String>,
    config3: Arc<Mutex<Option<EditDist3Config>>>,
    z_pattern: Option<Vec<u8>>,
    idx_num: i32,
    n_row: usize,
    n_alloc: usize,
    i_row: usize,
    i_lang: i32,
    i_top: i32,
    i_scope: i32,
    n_search: i32,
    /// `pFullScan`: the rows of the shadow query of a full table scan
    full_scan: Option<Vec<Vec<Value>>>,
    a: Vec<Spellfix1Row>,
}

/// `spellfix1Score(iDistance, iRank)`: adjust a distance measurement by the words rank in
/// order to show preference to common words.
fn spellfix1_score(i_distance: i32, mut i_rank: i32) -> i32 {
    let mut i_log2 = 0;
    while i_rank > 0 {
        i_log2 += 1;
        i_rank >>= 1;
    }
    i_distance + 32 - i_log2
}

impl Spellfix1Cursor {
    /// `spellfix1ResetCursor()`
    fn reset(&mut self) {
        self.a.truncate(0);
        self.n_row = 0;
        self.i_row = 0;
        self.n_search = 0;
        self.full_scan = None;
    }

    /// `spellfix1FilterForMatch()`
    fn filter_for_match(&mut self, ctx: &mut dyn VTabHostContext, args: &[Value]) -> Result<()> {
        let idx_num = self.idx_num;
        let mut i_limit = 20i32;
        let i_scope_out = 3;
        let mut i_lang = 0i32;
        let mut idx = 1usize;
        let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
        // Load the cost table if we have not already done so
        if let Some(t) = &self.z_cost_table {
            let mut cfg = self.config3.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if cfg.is_none() {
                let sql = format!("SELECT iLang, cFrom, cTo, iCost FROM \"{}\" WHERE iLang>=0 ORDER BY iLang", fmt_w(t));
                let rows = ctx.query_sql(&sql, &[])?;
                *cfg = Some(edit_dist3_config_load(&rows));
            }
        }
        let mut x_i_scope = 3i32; // Default scope if none specified by "WHERE scope=N"
        let mut x_i_max_dist = -1i32; // Maximum allowed edit distance
        if idx_num & 2 != 0 {
            i_lang = arg(idx).to_integer_lossy() as i32;
            idx += 1;
        }
        if idx_num & 4 != 0 {
            i_limit = arg(idx).to_integer_lossy() as i32;
            idx += 1;
            i_limit = i_limit.clamp(1, 100_000);
        }
        if idx_num & 8 != 0 {
            x_i_scope = arg(idx).to_integer_lossy() as i32;
            idx += 1;
            x_i_scope = x_i_scope.clamp(1, SPELLFIX_MX_HASH as i32 - 2);
        }
        if idx_num & (16 | 32) != 0 {
            x_i_max_dist = arg(idx).to_integer_lossy() as i32;
            if idx_num & 16 != 0 {
                x_i_max_dist -= 1;
            }
            if x_i_max_dist < 0 {
                x_i_max_dist = 0;
            }
        }
        self.reset();
        // spellfix1ResizeCursor(pCur, iLimit)
        self.n_alloc = i_limit as usize;
        let Some(z_match_this) = value_bytes(&arg(0)) else { return Ok(()) };
        let config = self.config3.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let (lang, p_match_str3) = match &config {
            Some(c) => {
                let lang = edit_dist3_find_lang(c, i_lang);
                let s = edit_dist3_from_string_new(&lang, &z_match_this);
                (Some(lang), Some(s))
            }
            None => (None, None),
        };
        let z_pattern = transliterate(&z_match_this);
        self.z_pattern = Some(z_pattern.clone());
        let mut n_pattern = z_pattern.len();
        if n_pattern > 0 && z_pattern[n_pattern - 1] == b'*' {
            n_pattern -= 1;
        }
        let sql = format!(
            "SELECT id, word, rank, coalesce(k1,word)  FROM \"{}\".\"{}_vocab\" WHERE langid={i_lang} AND k2>=?1 AND k2<?2",
            fmt_w(&self.z_db_name),
            fmt_w(&self.z_table_name)
        );
        self.i_lang = i_lang;
        // spellfix1RunQuery(&x, zPattern, nPattern)
        let z_query = &z_pattern[..n_pattern];
        let mut i_scope = x_i_scope;
        let z_class_full = phonetic_hash(z_query);
        let mut z_class = z_class_full;
        let mut n_class = z_class.len();
        if n_class > SPELLFIX_MX_HASH - 2 {
            n_class = SPELLFIX_MX_HASH - 2;
            z_class.truncate(n_class);
        }
        if n_class as i32 <= i_scope {
            i_scope = if n_class > 2 { n_class as i32 - 1 } else { n_class as i32 };
        }
        let sc = i_scope as usize;
        let z_hash1: Vec<u8> = z_class[..sc].to_vec();
        let mut z_hash2 = z_hash1.clone();
        z_hash2.push(b'Z');
        let s = |b: &[u8]| Value::Text(String::from_utf8_lossy(b).into_owned());
        let rows = ctx.query_sql(&sql, &[s(&z_hash1), s(&z_hash2)])?;
        let mut i_worst = 0i32;
        let mut idx_worst = 0usize;
        for row in &rows {
            let mut i_matchlen = -1i32;
            let i_rank = row.get(2).map_or(0, |v| v.to_integer_lossy() as i32);
            let i_dist;
            if let (Some(m3), Some(lang)) = (&p_match_str3, &lang) {
                let z_word = row.get(1).and_then(value_bytes).unwrap_or_default();
                i_dist = edit_dist3_core(m3, &z_word, lang, Some(&mut i_matchlen));
            } else {
                let Some(z_k1) = row.get(3).and_then(value_bytes) else { continue };
                i_dist = editdist1(Some(&z_pattern), Some(&z_k1), None);
            }
            if i_dist < 0 {
                return Err(if i_dist == -4 {
                    SqliteError::new(ErrorCode::TooBig, "string or blob too big")
                } else {
                    nomem()
                });
            }
            self.n_search += 1;
            // If there is a "distance < $dist" or "distance <= $dist" constraint, check if
            // this row meets it. If not, process the next row. Otherwise, if the pCur->a[]
            // array is already full and no explicit "top = ?" constraint was present in the
            // query, grow the array to ensure there is room for the new entry.
            if x_i_max_dist >= 0 {
                if i_dist > x_i_max_dist {
                    continue;
                }
                if self.n_row >= self.n_alloc && self.idx_num & SPELLFIX_IDXNUM_TOP == 0 {
                    self.n_alloc = self.n_alloc * 2 + 10;
                }
            }
            let mut i_score = spellfix1_score(i_dist, i_rank);
            let slot = if self.n_row < self.n_alloc {
                self.n_row
            } else if i_score < i_worst {
                idx_worst
            } else {
                continue;
            };
            let new_row = Spellfix1Row {
                i_rowid: row.first().map_or(0, Value::to_integer_lossy),
                z_word: row.get(1).and_then(value_bytes).unwrap_or_default(),
                i_rank,
                i_distance: i_dist,
                i_score,
                i_matchlen,
                z_hash: z_hash1.clone(),
            };
            if slot < self.a.len() {
                self.a[slot] = new_row;
            } else {
                self.a.push(new_row);
            }
            if self.n_row < self.n_alloc {
                self.n_row += 1;
            }
            if self.n_row == self.n_alloc {
                i_worst = self.a[0].i_score;
                idx_worst = 0;
                for i in 1..self.n_row {
                    i_score = self.a[i].i_score;
                    if i_worst < i_score {
                        i_worst = i_score;
                        idx_worst = i;
                    }
                }
            }
        }
        // qsort(pCur->a, pCur->nRow, sizeof(pCur->a[0]), spellfix1RowCompare)
        self.a.truncate(self.n_row);
        self.a.sort_by(|x, y| x.i_score.cmp(&y.i_score));
        self.i_top = i_limit;
        self.i_scope = i_scope_out;
        Ok(())
    }

    /// `spellfix1FilterForFullScan()`
    fn filter_for_full_scan(&mut self, ctx: &mut dyn VTabHostContext, args: &[Value]) -> Result<()> {
        self.reset();
        let sql = format!(
            "SELECT word, rank, NULL, langid, id FROM \"{}\".\"{}_vocab\"{}",
            fmt_w(&self.z_db_name),
            fmt_w(&self.z_table_name),
            if self.idx_num & 64 != 0 { " WHERE rowid=?" } else { "" }
        );
        let params: Vec<Value> = if self.idx_num & 64 != 0 { vec![args.first().cloned().unwrap_or(Value::Null)] } else { Vec::new() };
        self.full_scan = Some(ctx.query_sql(&sql, &params)?);
        self.n_row = 0;
        self.i_row = 0;
        Ok(())
    }
}

impl VirtualCursor for Spellfix1Cursor {
    /// `spellfix1Filter()`
    fn filter(&mut self, ctx: &mut dyn VTabHostContext, idx_num: i32, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        self.idx_num = idx_num;
        if idx_num & 1 != 0 { self.filter_for_match(ctx, args) } else { self.filter_for_full_scan(ctx, args) }
    }

    /// `spellfix1Next()`
    fn next(&mut self) -> Result<()> {
        if let Some(rows) = &self.full_scan {
            if self.i_row < rows.len() {
                self.i_row += 1;
            }
        } else if self.i_row < self.n_row {
            self.i_row += 1;
        }
        Ok(())
    }

    /// `spellfix1Eof()`
    fn eof(&self) -> bool {
        match &self.full_scan {
            Some(rows) => self.i_row >= rows.len(),
            None => self.i_row >= self.n_row,
        }
    }

    /// `spellfix1Column()`
    fn column(&self, i: usize) -> Result<Value> {
        if let Some(rows) = &self.full_scan {
            return Ok(if i <= SPELLFIX_COL_LANGID { rows[self.i_row][i].clone() } else { Value::Null });
        }
        let r = &self.a[self.i_row];
        let text = |b: &[u8]| Value::Text(String::from_utf8_lossy(b).into_owned());
        Ok(match i {
            SPELLFIX_COL_WORD => text(&r.z_word),
            SPELLFIX_COL_RANK => Value::Integer(i64::from(r.i_rank)),
            2 => Value::Integer(i64::from(r.i_distance)),
            SPELLFIX_COL_LANGID => Value::Integer(i64::from(self.i_lang)),
            SPELLFIX_COL_SCORE => Value::Integer(i64::from(r.i_score)),
            SPELLFIX_COL_MATCHLEN => {
                let mut i_matchlen = r.i_matchlen;
                if i_matchlen < 0 {
                    let z_pattern = self.z_pattern.clone().unwrap_or_default();
                    let n_pattern = z_pattern.len();
                    let z_word = &r.z_word;
                    if n_pattern > 0 && z_pattern[n_pattern - 1] == b'*' {
                        let z_translit = transliterate(z_word);
                        let res = editdist1(Some(&z_pattern), Some(&z_translit), Some(&mut i_matchlen));
                        if res < 0 {
                            return Err(if res == -4 {
                                SqliteError::new(ErrorCode::TooBig, "string or blob too big")
                            } else {
                                nomem()
                            });
                        }
                        i_matchlen = translen_to_charlen(z_word, i_matchlen);
                    } else {
                        i_matchlen = utf8_charlen(z_word);
                    }
                }
                Value::Integer(i64::from(i_matchlen))
            }
            SPELLFIX_COL_PHONEHASH => text(&r.z_hash),
            SPELLFIX_COL_TOP => Value::Integer(i64::from(self.i_top)),
            SPELLFIX_COL_SCOPE => Value::Integer(i64::from(self.i_scope)),
            SPELLFIX_COL_SRCHCNT => Value::Integer(i64::from(self.n_search)),
            _ => Value::Null,
        })
    }

    /// `spellfix1Rowid()`
    fn rowid(&self) -> Result<i64> {
        if let Some(rows) = &self.full_scan {
            return Ok(rows[self.i_row][4].to_integer_lossy());
        }
        Ok(self.a[self.i_row].i_rowid)
    }
}
