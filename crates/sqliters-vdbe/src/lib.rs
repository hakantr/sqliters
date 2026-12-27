//! `sqliters-vdbe`: SQLite Virtual Database Engine (VDBE) bytecode representation,
//! disassembler (`EXPLAIN`), and register-based execution machine ported from `sqlite/src/vdbe.c`.
#![forbid(unsafe_code)]

pub mod analyze_c;
pub mod alter_c;
pub mod attach_c;
pub mod date;
mod func_c;
pub mod functions;
pub mod opcodes;
pub mod printf;
#[doc(hidden)]
pub mod progdump;
pub mod storage_api;
#[cfg(feature = "x-unicode")]
pub mod unicode;
#[cfg(feature = "x-uuid")]
pub mod uuid;
pub mod vdbe;
pub mod vdbeaux;
pub mod vdbeaux_rt;
pub mod vdbemem;
pub mod vdbesort;

#[doc(hidden)]
pub use sqliters_types::function_aux;

use sqliters_types::{TextEncoding, TypeAffinity, Value};

pub use func_c::eval_registered_like;
pub use functions::{
    AccumulatorTable, AggregateAccumulator, AggregateKind, CompiledLikePattern, FastSumAccum,
    TestFunctionsScope, VmRuntimeContext, builtin_scalar_flags, builtin_window_arity,
    eval_scalar_function, eval_scalar_function_rt, eval_scalar_function_rt_with_strict,
    format_i64_into_stack, format_utc_date, format_utc_time, format_utc_timestamp,
    is_builtin_window_only_function, parse_escape_char, sqlite_glob_match, sqlite_like_match,
    system_utc_millis, utc_ymdhms_from_unix_ms, validate_function_call,
};
pub use storage_api::BtreeAccess;

pub fn eval_cast(val: Value, type_name: &str) -> Value {
    eval_cast_with_encoding(val, type_name, TextEncoding::Utf8)
}


pub fn eval_cast_with_encoding(val: Value, type_name: &str, enc: TextEncoding) -> Value {
    if val.is_null() {
        return Value::Null;
    }
    match TypeAffinity::from_declared_type(type_name) {
        TypeAffinity::Blob => match val {
            Value::Blob(_) => val,
            other => {
                let s = other.to_text_lossy();
                let bytes = match enc {
                    TextEncoding::Utf8 => s.into_bytes(),
                    TextEncoding::Utf16Le => s.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                    TextEncoding::Utf16Be => s.encode_utf16().flat_map(u16::to_be_bytes).collect(),
                };
                Value::Blob(bytes)
            }
        },
        TypeAffinity::Text => match val {
            Value::Blob(b) if enc != TextEncoding::Utf8 => {
                let text = enc.decode_bytes(&b);
                if text.contains(char::REPLACEMENT_CHARACTER) && text.contains('\0') {
                    // Preserve the existing result for ill-formed UTF-16. A literal
                    // replacement character round-trips to the original code units.
                    let mut encoded = Vec::new();
                    enc.encode_into(&text, &mut encoded);
                    if encoded != b[..b.len() & !1] {
                        return Value::Text(decode_blob_for_cast(&b, enc));
                    }
                }
                Value::Text(text)
            }
            Value::Blob(b) => Value::Text(decode_blob_for_cast(&b, enc)),
            other => Value::Text(other.to_text_lossy()),
        },
        // sqlite3VdbeMemCast(): sqlite3VdbeMemIntegerify / Realify / Numerify on the cell; a
        // BLOB's bytes are read as text in the database encoding (OP_Blob sets pOut->enc)
        aff @ (TypeAffinity::Integer | TypeAffinity::Real | TypeAffinity::Numeric) => {
            let mut mem = vdbemem::Mem::from_value(&val);
            if matches!(val, Value::Blob(_)) {
                mem.enc = match enc {
                    TextEncoding::Utf8 => 1,
                    TextEncoding::Utf16Le => 2,
                    TextEncoding::Utf16Be => 3,
                };
            }
            match aff {
                TypeAffinity::Integer => mem.integerify(),
                TypeAffinity::Real => mem.realify(),
                _ => mem.numerify(),
            }
            mem.to_value()
        }
    }
}

fn decode_blob_for_cast(b: &[u8], enc: TextEncoding) -> String {
    match enc {
        TextEncoding::Utf8 => String::from_utf8_lossy(b).into_owned(),
        TextEncoding::Utf16Le => {
            let units: Vec<u16> = b
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&u| u != 0)
                .collect();
            String::from_utf16_lossy(&units)
        }
        TextEncoding::Utf16Be => {
            let units: Vec<u16> = b
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .take_while(|&u| u != 0)
                .collect();
            String::from_utf16_lossy(&units)
        }
    }
}



pub mod utf;
