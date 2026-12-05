//! Tcl dispatch for the FTS5 test fixture's live auxiliary-function context.

use std::sync::{Arc, atomic::{AtomicU64, Ordering}};

use sqliters_core::{Fts5TestAuxContext, Fts5TestTokenizer, Fts5TokenSink, Fts5TokenizeMode};
use sqliters_types::{ErrorCode, Result, SqliteError, Value};

use crate::expr::{parse_tcl_bool, parse_tcl_int};
use crate::harness::{
    enter_interp_scope, sqlite_err_name, tcl_return_to_sqlite_value, value_to_tcl_arg_str,
    with_active_interp,
};
use crate::interp::{ScopedTclCommand, TclControl, TclInterp, TclResult, TclScalar};
use crate::list::parse_list;

mod matchinfo;
pub(crate) use matchinfo::{MatchinfoAllocationFault, evaluate as eval_matchinfo};

static NEXT_COMMAND: AtomicU64 = AtomicU64::new(0);

pub(crate) fn eval_auxiliary(
    context: &mut Fts5TestAuxContext<'_>,
    script: &str,
    args: &[Value],
) -> Result<Value> {
    with_active_interp(|interp| {
        let mut api = AuxiliaryCommand::new(context);
        let mut words = parse_list(script).map_err(aux_error)?;
        words.push(api.name.clone());
        let mut bytearrays = vec![false; words.len()];
        for arg in args {
            words.push(value_to_tcl_arg_str(arg));
            bytearrays.push(matches!(arg, Value::Blob(_)));
        }
        let frame = interp.frame_idx_internal();
        interp.set_frame_idx_internal(0);
        let result = interp.with_scoped_command(&mut api, |interp| {
            interp.dispatch_command_with_types(&words, &bytearrays)
        });
        interp.set_frame_idx_internal(frame);
        match result {
            Ok(value) => Ok(tcl_return_to_sqlite_value(
                &value,
                "any",
                interp.last_result_is_bytearray,
            )),
            Err(error) => Err(aux_error(error.err_msg())),
        }
    })
    .unwrap_or_else(|| Err(aux_error("no active Tcl interpreter")))
}

fn aux_error(message: impl Into<String>) -> SqliteError {
    SqliteError::new(ErrorCode::Error, message)
}

fn tcl_error(error: SqliteError) -> TclControl {
    TclControl::Error(sqlite_err_name(error.extended_code).to_owned())
}

fn tokenize_in_scope<T>(interp: &mut TclInterp<'_>, operation: impl FnOnce() -> Result<T>) -> TclResult<T> {
    let _bound = enter_interp_scope(interp);
    operation().map_err(tcl_error)
}

fn int_arg(text: &str) -> TclResult<i32> {
    parse_tcl_int(text.trim())
        .and_then(|n| {
            i32::try_from(n)
                .ok()
                .or_else(|| u32::try_from(n).ok().map(|n| n as i32))
        })
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{text}\"")))
}

fn bool_arg(text: &str) -> TclResult<bool> {
    parse_tcl_bool(text)
        .map_err(|_| TclControl::Error(format!("expected boolean value but got \"{text}\"")))
}

fn optional_text(value: Option<Vec<u8>>) -> String {
    value
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

const API_SUBCOMMANDS: &[(&str, usize, &str)] = &[
    ("xColumnCount", 0, ""),
    ("xRowCount", 0, ""),
    ("xColumnTotalSize", 1, "COL"),
    ("xTokenize", 2, "TEXT SCRIPT"),
    ("xPhraseCount", 0, ""),
    ("xPhraseSize", 1, "PHRASE"),
    ("xInstCount", 0, ""),
    ("xInst", 1, "IDX"),
    ("xRowid", 0, ""),
    ("xColumnText", 1, "COL"),
    ("xColumnSize", 1, "COL"),
    ("xQueryPhrase", 2, "PHRASE SCRIPT"),
    ("xSetAuxdata", 1, "VALUE"),
    ("xGetAuxdata", 1, "CLEAR"),
    ("xSetAuxdataInt", 1, "INTEGER"),
    ("xGetAuxdataInt", 1, "CLEAR"),
    ("xPhraseForeach", 4, "IPHRASE COLVAR OFFVAR SCRIPT"),
    ("xPhraseColumnForeach", 3, "IPHRASE COLVAR SCRIPT"),
    ("xQueryToken", 2, "IPHRASE ITERM"),
    ("xInstToken", 2, "IDX ITERM"),
    ("xColumnLocale", 1, "COL"),
];

struct AuxiliaryCommand<'cmd, 'cursor> {
    name: String,
    context: &'cmd mut Fts5TestAuxContext<'cursor>,
}

impl<'cmd, 'cursor> AuxiliaryCommand<'cmd, 'cursor> {
    fn new(context: &'cmd mut Fts5TestAuxContext<'cursor>) -> Self {
        let id = NEXT_COMMAND.fetch_add(1, Ordering::Relaxed);
        Self {
            name: format!("f5t_{id}"),
            context,
        }
    }

    fn resolve(&self, args: &[String]) -> TclResult<&'static str> {
        let [option, args @ ..] = args else {
            return Err(self.wrong_args("SUB-COMMAND"));
        };
        let exact = API_SUBCOMMANDS.iter().find(|entry| entry.0 == option);
        let mut prefixes = API_SUBCOMMANDS
            .iter()
            .filter(|entry| entry.0.starts_with(option));
        let first = prefixes.next();
        let ambiguous = prefixes.next().is_some();
        let Some(&(name, count, usage)) = exact.or_else(|| first.filter(|_| !ambiguous)) else {
            let names = API_SUBCOMMANDS
                .iter()
                .map(|entry| entry.0)
                .collect::<Vec<_>>();
            let (last, rest) = names.split_last().unwrap();
            let kind = if ambiguous { "ambiguous" } else { "bad" };
            return Err(TclControl::Error(format!(
                "{kind} SUB-COMMAND \"{option}\": must be {}, or {last}",
                rest.join(", "),
            )));
        };
        if args.len() != count {
            return Err(self.wrong_args(usage));
        }
        Ok(name)
    }

    fn wrong_args(&self, usage: &str) -> TclControl {
        let extra = if usage.is_empty() {
            "".to_owned()
        } else {
            format!(" {usage}")
        };
        TclControl::Error(format!("wrong # args: should be \"{}{extra}\"", self.name))
    }

    fn query_phrase(
        &mut self,
        interp: &mut TclInterp<'_>,
        phrase: i32,
        script: &str,
    ) -> TclResult<String> {
        let words = parse_list(script).map_err(TclControl::Error)?;
        self.context
            .query_phrase(phrase, |context| {
                let mut command = AuxiliaryCommand::new(context);
                let mut call = words.clone();
                call.push(command.name.clone());
                let result = interp
                    .with_scoped_command(&mut command, |interp| interp.dispatch_command(&call));
                match result.as_deref() {
                    Ok("") | Ok("SQLITE_OK") => Ok(true),
                    Ok("SQLITE_DONE") => Ok(false),
                    _ => Err(aux_error("phrase callback failed")),
                }
            })
            .map_err(tcl_error)?;
        Ok(String::new())
    }

    fn tokenize(
        &mut self,
        interp: &mut TclInterp<'_>,
        text: &str,
        script: &str,
    ) -> TclResult<String> {
        let words = parse_list(script).map_err(TclControl::Error)?;
        let mut tokens = Vec::new();
        tokenize_in_scope(interp, || self.context.tokenize(text.as_bytes(), &mut |token, start, end| {
                tokens.push((String::from_utf8_lossy(token).into_owned(), start, end));
            }))?;
        for (token, start, end) in tokens {
            let mut call = words.clone();
            call.extend([token, start.to_string(), end.to_string()]);
            let result =
                interp.with_scoped_command(self, |interp| interp.dispatch_command(&call))?;
            match result.as_str() {
                "" | "SQLITE_OK" => {}
                "SQLITE_DONE" => break,
                _ => return Err(TclControl::Error(result)),
            }
        }
        Ok(String::new())
    }

    fn foreach(
        &mut self,
        interp: &mut TclInterp<'_>,
        rows: impl IntoIterator<Item = (i32, Option<i32>)>,
        column_var: &str,
        offset_var: Option<&str>,
        script: &str,
    ) -> TclResult<String> {
        let mut result = String::new();
        for (column, offset) in rows {
            interp
                .set_var(column_var, column.to_string())
                .map_err(TclControl::Error)?;
            if let (Some(name), Some(offset)) = (offset_var, offset) {
                interp
                    .set_var(name, offset.to_string())
                    .map_err(TclControl::Error)?;
            }
            match interp.with_scoped_command(self, |interp| interp.eval(script)) {
                Ok(value) => result = value,
                Err(TclControl::Continue) => result.clear(),
                Err(TclControl::Break) => return Ok(String::new()),
                Err(_) => return Err(TclControl::Error("SQLITE_ERROR".to_owned())),
            }
        }
        Ok(result)
    }
}

impl ScopedTclCommand for AuxiliaryCommand<'_, '_> {
    fn accepts(&self, name: &str) -> bool {
        self.name == name
    }

    fn invoke(
        &mut self,
        interp: &mut TclInterp<'_>,
        _name: &str,
        args: &[String],
        types: &[bool],
    ) -> TclResult<String> {
        let command = self.resolve(args)?;
        match (command, &args[1..]) {
            ("xColumnCount", []) => Ok(self.context.column_count().to_string()),
            ("xRowid", []) => Ok(self.context.rowid().to_string()),
            ("xRowCount", []) => self
                .context
                .row_count()
                .map(|n| n.to_string())
                .map_err(tcl_error),
            ("xPhraseCount", []) => Ok(self.context.phrase_count().to_string()),
            ("xPhraseSize", [phrase]) => Ok(self.context.phrase_size(int_arg(phrase)?).to_string()),
            ("xInstCount", []) => tokenize_in_scope(interp, || self.context.instance_count())
                .map(|n| n.to_string()),
            ("xInst", [index]) => {
                let index = int_arg(index)?;
                let (phrase, column, offset) = tokenize_in_scope(interp, || self.context.instance(index))?;
                Ok(format!("{phrase} {column} {offset}"))
            }
            ("xInstToken", [index, token]) => {
                let (index, token) = (int_arg(index)?, int_arg(token)?);
                tokenize_in_scope(interp, || self.context.instance_token(index, token)).map(optional_text)
            }
            ("xQueryToken", [phrase, token]) => self
                .context
                .query_token(int_arg(phrase)?, int_arg(token)?)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .map_err(tcl_error),
            ("xColumnTotalSize", [column]) => self
                .context
                .column_total_size(int_arg(column)?)
                .map(|n| n.to_string())
                .map_err(tcl_error),
            ("xColumnSize", [column]) => {
                let column = int_arg(column)?;
                tokenize_in_scope(interp, || self.context.column_size(column)).map(|n| n.to_string())
            }
            ("xColumnText", [column]) => self
                .context
                .column_text(int_arg(column)?)
                .map(optional_text)
                .map_err(tcl_error),
            ("xColumnLocale", [column]) => self
                .context
                .column_locale(int_arg(column)?)
                .map(optional_text)
                .map_err(tcl_error),
            ("xQueryPhrase", [phrase, script]) => {
                self.query_phrase(interp, int_arg(phrase)?, script)
            }
            ("xTokenize", [text, script]) => self.tokenize(interp, text, script),
            ("xPhraseForeach", [phrase, column, offset, script]) => {
                let phrase = int_arg(phrase)?;
                let rows = tokenize_in_scope(interp, || self.context.phrase_positions(phrase))?;
                self.foreach(
                    interp,
                    rows.into_iter().map(|(c, p)| (c, Some(p))),
                    column,
                    Some(offset),
                    script,
                )
            }
            ("xPhraseColumnForeach", [phrase, column, script]) => {
                let phrase = int_arg(phrase)?;
                let rows = tokenize_in_scope(interp, || self.context.phrase_columns(phrase))?;
                self.foreach(
                    interp,
                    rows.into_iter().map(|c| (c, None)),
                    column,
                    None,
                    script,
                )
            }
            ("xSetAuxdata", [text]) => {
                let value = TclScalar {
                    text: text.clone(),
                    bytearray: types.get(1).copied().unwrap_or(false),
                    canonical_list: false,
                    rep: crate::interp::Rep::Infer,
                };
                self.context.set_auxdata(Box::new(value));
                Ok(String::new())
            }
            ("xGetAuxdata", [clear]) => {
                let value = self.context.auxdata::<TclScalar>(bool_arg(clear)?);
                interp.last_result_is_bytearray =
                    value.as_ref().is_some_and(|value| value.bytearray);
                Ok(value.map(|value| value.text).unwrap_or_default())
            }
            ("xSetAuxdataInt", [number]) => {
                self.context.set_auxdata(Box::new(int_arg(number)?));
                Ok(String::new())
            }
            ("xGetAuxdataInt", [clear]) => Ok(self
                .context
                .auxdata::<i32>(bool_arg(clear)?)
                .unwrap_or(0)
                .to_string()),
            _ => Err(self.wrong_args("SUB-COMMAND")),
        }
    }
}

pub(crate) fn create_tokenizer(script: &str, args: &[String]) -> Result<Arc<Fts5TestTokenizer>> {
    let mut words = parse_list(script).map_err(aux_error)?;
    words.extend_from_slice(args);
    let callback = with_active_interp(|interp| {
        let frame = interp.frame_idx_internal();
        interp.set_frame_idx_internal(0);
        let result = if words.is_empty() { Ok(String::new()) } else { interp.dispatch_command(&words) };
        interp.set_frame_idx_internal(frame);
        result.map_err(|error| aux_error(error.err_msg()))
    }).unwrap_or_else(|| Err(aux_error("no active Tcl interpreter")))?;
    Ok(Arc::new(move |mode, text, locale, emit| run_tokenizer(&callback, mode, text, locale, emit)))
}

fn run_tokenizer(
    script: &str,
    mode: Fts5TokenizeMode,
    text: &[u8],
    locale: Option<&[u8]>,
    emit: &mut Fts5TokenSink<'_>,
) -> Result<()> {
    let mut words = parse_list(script).map_err(aux_error)?;
    let flag = match mode {
        Fts5TokenizeMode::Document => "document",
        Fts5TokenizeMode::Query => "query",
        Fts5TokenizeMode::PrefixQuery => "prefixquery",
        Fts5TokenizeMode::Auxiliary => "aux",
    };
    words.push(flag.to_owned());
    words.push(String::from_utf8_lossy(text).into_owned());
    with_active_interp(|interp| {
        let mut api = TokenizerCommands { emit, locale };
        let frame = interp.frame_idx_internal();
        interp.set_frame_idx_internal(0);
        let result = interp.with_scoped_command(&mut api, |interp| interp.dispatch_command(&words));
        interp.set_frame_idx_internal(frame);
        result.map(|_| ()).map_err(|_| aux_error("SQL logic error"))
    }).unwrap_or_else(|| Err(aux_error("no active Tcl interpreter")))
}

pub(crate) fn emit_token_args(args: &[String]) -> TclResult<(&str, usize, usize, bool)> {
    let (colocated, text, start, end) = match args {
        [text, start, end] => (false, text, start, end),
        [option, text, start, end] if option.len() >= 2 && "-colocated".starts_with(option) => {
            (true, text, start, end)
        }
        _ => return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_fts5_token ?-colocated? TEXT START END\"".to_owned(),
        )),
    };
    let start = usize::try_from(int_arg(start)?).map_err(|_| TclControl::Error("SQLITE_RANGE".to_owned()))?;
    let end = usize::try_from(int_arg(end)?).map_err(|_| TclControl::Error("SQLITE_RANGE".to_owned()))?;
    Ok((text, start, end, colocated))
}

struct TokenizerCommands<'a, 'b> {
    emit: &'a mut Fts5TokenSink<'b>,
    locale: Option<&'a [u8]>,
}

impl ScopedTclCommand for TokenizerCommands<'_, '_> {
    fn accepts(&self, name: &str) -> bool {
        matches!(name, "sqlite3_fts5_token" | "sqlite3_fts5_locale")
    }

    fn invoke(
        &mut self,
        _interp: &mut TclInterp<'_>,
        name: &str,
        args: &[String],
        _bytearrays: &[bool],
    ) -> TclResult<String> {
        if name == "sqlite3_fts5_locale" {
            if !args.is_empty() {
                return Err(TclControl::Error("wrong # args: should be \"sqlite3_fts5_locale\"".to_owned()));
            }
            return Ok(String::from_utf8_lossy(self.locale.unwrap_or_default()).into_owned());
        }
        let (text, start, end, colocated) = emit_token_args(args)?;
        (self.emit)(text.as_bytes(), start, end, colocated);
        Ok("SQLITE_OK".to_owned())
    }
}
