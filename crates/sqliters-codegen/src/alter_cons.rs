//! The constraint functions of alter.c that ALTER TABLE ... ADD|DROP CONSTRAINT, ALTER COLUMN
//! ... SET|DROP NOT NULL and ADD COLUMN programs call: `sqlite_drop_constraint`,
//! `sqlite_add_constraint`, `sqlite_find_constraint`, `sqlite_fail` and `sqlite_check_type`.
//! They edit or test the text of a CREATE TABLE statement token by token.

use crate::consts::*;
use crate::rename::{FuncArg, FuncOutcome, get_constraint_token};
use crate::tk::*;
use crate::tokenize::sqlite3_get_token;

/// `SQLITE_INTEGER`: the value type of an integer argument (`sqlite3_value_type()`)
const SQLITE_INTEGER: i32 = 1;

/// `sqlite3GetToken(&z[iOff], &t)` past the end of the text: C reads the terminating NUL, a
/// TK_ILLEGAL token of no bytes.
fn get_token(z: &[u8], i_off: usize) -> (usize, u8) {
    if i_off >= z.len() {
        return (0, TK_ILLEGAL);
    }
    sqlite3_get_token(&z[i_off..])
}

/// `getConstraintToken(&z[iOff], &t)`
fn constraint_token(z: &[u8], i_off: usize) -> (usize, u8) {
    if i_off >= z.len() {
        return (0, TK_ILLEGAL);
    }
    get_constraint_token(&z[i_off..])
}

/// `getWhitespace(z)`: the number of bytes of leading whitespace/comments in `z[i_off..]`.
fn get_whitespace(z: &[u8], i_off: usize) -> usize {
    let mut n_ret = 0;
    loop {
        let (n, t) = get_token(z, i_off + n_ret);
        if t != TK_SPACE && t != TK_COMMENT {
            break;
        }
        n_ret += n;
    }
    n_ret
}

/// `getConstraint(z, eTok)`: `z[i_off..]` points into the body of a constraint, specifically
/// the second token of the constraint definition (for an unnamed NOT NULL constraint, the
/// first byte past the NOT keyword). `e_tok` may be the token value of the first token of the
/// constraint (TK_CHECK, TK_REFERENCES, TK_NOT, ...) or zero. TK_REFERENCES or TK_FOREIGN
/// enable special parsing to find the end of the foreign-key constraint definition; TK_NOT
/// finds the end of a NOT NULL constraint including its optional ON CONFLICT clause. Returns
/// the number of bytes until the end of the constraint.
fn get_constraint(z: &[u8], i0: usize, mut e_tok: u8) -> usize {
    let mut i_off = 0;
    let mut prev = 0u8;

    if e_tok == TK_FOREIGN {
        // For a FOREIGN KEY constraint, use getConstraint() to parse everything up to the
        // REFERENCES keyword. Then getConstraintToken() to consume the TK_REFERENCES token
        // itself. Then fall through to the special handling for TK_REFERENCES below.
        i_off = get_constraint(z, i0, 0);
        let (n, t) = constraint_token(z, i0 + i_off);
        i_off += n;
        e_tok = t;
    }
    if e_tok == TK_REFERENCES {
        // REFERENCES is followed by a table name. Gobble this up here in case the table name
        // is a fallback token like TK_GENERATED.
        i_off += constraint_token(z, i0 + i_off).0;

        // If the table names is followed by a parenthesized list of columns, also skip that,
        // lest the close ")" end the constraint in the while loop below.
        i_off += get_whitespace(z, i0 + i_off);
        if z.get(i0 + i_off) == Some(&b'(') {
            i_off += constraint_token(z, i0 + i_off).0;
        }
    }

    // Now, the current constraint proceeds until the next occurrence of one of the following
    // tokens:
    //
    //   CONSTRAINT, PRIMARY, NOT, UNIQUE, CHECK, DEFAULT,
    //   COLLATE, REFERENCES, FOREIGN, GENERATED, AS, RP, or COMMA
    //
    // Also exit the loop if ILLEGAL turns up.
    //
    // Exceptions:
    //
    //   *  For NOT NULL constraints, also terminate at DEFERRABLE
    //
    //   *  Do not terminate at DEFAULT if the previous token was SET
    loop {
        let (n, t) = constraint_token(z, i0 + i_off);
        if t == TK_CONSTRAINT
            || t == TK_PRIMARY
            || t == TK_UNIQUE
            || t == TK_CHECK
            || t == TK_COLLATE
            || t == TK_REFERENCES
            || (t == TK_DEFAULT && prev != TK_SET)
            || t == TK_FOREIGN
            || t == TK_RP
            || t == TK_COMMA
            || t == TK_ILLEGAL
            || t == TK_AS
            || t == TK_GENERATED
            || (e_tok == TK_NOT && t == TK_DEFERRABLE)
        {
            break;
        }
        if t == TK_NOT && (e_tok != TK_REFERENCES || constraint_token(z, i0 + i_off + n).1 != TK_DEFERRABLE) {
            // NOT ends the constraint unless eTok is TK_REFERENCES and the next token is
            // DEFERRABLE
            break;
        }
        i_off += n;
        prev = t;
    }
    i_off
}

/// `quotedCompare(ctx, t, zQuote, nQuote, zCmp, &res)`: compare the (possibly quoted)
/// constraint name `z_quote` against `z_cmp`: true if they differ.
fn quoted_compare(t: u8, z_quote: &[u8], z_cmp: &str) -> bool {
    if t == TK_ILLEGAL {
        return true;
    }
    let z_copy = crate::util::sqlite3_dequote(&String::from_utf8_lossy(z_quote));
    !z_copy.eq_ignore_ascii_case(z_cmp)
}

/// `skipCreateTable(ctx, zSql, &iOff)`: the offset of the first character past the first "("
/// of the CREATE TABLE statement `z`, or SQLITE_CORRUPT.
fn skip_create_table(z: &[u8]) -> Result<usize, FuncOutcome> {
    let mut i_off = 0;
    loop {
        let (n, t) = get_token(z, i_off);
        i_off += n;
        if t == TK_LP {
            break;
        }
        if t == TK_ILLEGAL {
            return Err(FuncOutcome::ErrorCode(SQLITE_CORRUPT));
        }
    }
    Ok(i_off)
}

/// `dropConstraintFunc(ctx, NotUsed, argv)`: the internal SQL function
///
///     sqlite_drop_constraint(SQL, INT)   -- Omit NOT NULL from the INT-th column
///     sqlite_drop_constraint(SQL, TEXT)  -- Omit the constraint named TEXT
///
/// Given an input CREATE TABLE statement, return a revised CREATE TABLE statement with a
/// constraint removed. `deferred_fk_pending`: `db->nDeferredCons>0 || db->nDeferredImmCons>0`.
pub fn sqlite_drop_constraint(argv: &[FuncArg], deferred_fk_pending: bool, limit: usize) -> FuncOutcome {
    let Some(z_sql_s) = argv[0].text.as_deref() else {
        return FuncOutcome::Null;
    };
    let z_sql = z_sql_s.as_bytes();

    // Jump past the "CREATE TABLE" bit.
    let mut i_off = match skip_create_table(z_sql) {
        Ok(o) => o,
        Err(e) => return e,
    };

    let (i_not_null, z_cons) = if argv[1].value_type == SQLITE_INTEGER {
        (argv[1].int as i32, None)
    } else {
        (-1, Some(argv[1].text.clone().unwrap_or_default()))
    };
    let mut i_start = 0usize;
    let mut i_end: i64 = 0;
    let mut t: u8;

    // Search for the named constraint within column definitions.
    let mut ii: i32 = 0;
    while i_end == 0 {
        // Now parse the column or table constraint definition. Search for the token
        // CONSTRAINT if this is a DROP CONSTRAINT command, or NOT in the right column if this
        // is a DROP NOT NULL.
        loop {
            i_start = i_off;
            let (n, tt) = constraint_token(z_sql, i_off);
            i_off += n;
            t = tt;
            if t == TK_CONSTRAINT && (z_cons.is_some() || i_not_null == ii) {
                // Check if this is the constraint we are searching for.
                let mut cmp = true;

                // Skip past any whitespace.
                i_off += get_whitespace(z_sql, i_off);

                // Compare the next token - which may be quoted - with the name of the
                // constraint being dropped.
                let (n_tok, tq) = constraint_token(z_sql, i_off);
                if let Some(z) = z_cons.as_deref() {
                    cmp = quoted_compare(tq, &z_sql[i_off..(i_off + n_tok).min(z_sql.len())], z);
                }
                i_off += n_tok;

                // The next token is usually the first token of the constraint definition. This
                // is enough to tell the type of the constraint - TK_NOT means it is a NOT
                // NULL, TK_CHECK a CHECK constraint etc.
                //
                // There is also the chance that the next token is TK_CONSTRAINT (or
                // TK_DEFAULT or TK_COLLATE), for example if a table has been created as
                // follows:
                //
                //    CREATE TABLE t1(cols, CONSTRAINT one CONSTRAINT two NOT NULL);
                //
                // In this case, allow the "CONSTRAINT one" bit to be dropped by this command
                // if that is what is requested, or to advance to the next iteration of the
                // loop with &zSql[iOff] still pointing to the CONSTRAINT keyword.
                let (n_tok, tc) = constraint_token(z_sql, i_off);
                t = tc;
                if t == TK_CONSTRAINT
                    || t == TK_DEFAULT
                    || t == TK_COLLATE
                    || t == TK_COMMA
                    || t == TK_RP
                    || t == TK_GENERATED
                    || t == TK_AS
                {
                    t = TK_CHECK;
                } else {
                    i_off += n_tok;
                    i_off += get_constraint(z_sql, i_off, t);
                }

                if !cmp || (i_not_null >= 0 && t == TK_NOT) {
                    let zc = z_cons.as_deref().unwrap_or("");
                    if t != TK_NOT && t != TK_CHECK && t != TK_REFERENCES && t != TK_FOREIGN {
                        return FuncOutcome::Error(format!("constraint may not be dropped: {zc}"));
                    }
                    if (t == TK_REFERENCES || t == TK_FOREIGN) && deferred_fk_pending {
                        return FuncOutcome::Error(format!(
                            "cannot drop foreign key {zc}: deferred foreign key violations are pending"
                        ));
                    }
                    i_end = i_off as i64;
                    break;
                }
            } else if t == TK_NOT && i_not_null == ii {
                if constraint_token(z_sql, i_off).1 == TK_NULL {
                    i_end = (i_off + get_constraint(z_sql, i_off, TK_NOT)) as i64;
                    break;
                }
            } else if t == TK_RP || t == TK_ILLEGAL {
                i_end = -1;
                break;
            } else if t == TK_COMMA {
                break;
            }
        }
        ii += 1;
    }

    // If the constraint has not been found it is an error.
    if i_end <= 0 {
        if let Some(z) = z_cons {
            // errorMPrintf(ctx, "no such constraint: %s", zCons) (alter.c:2918, :1213-1225): TOOBIG is NULL,
            // which is sqlite3_result_error_nomem()
            match sqliters_vdbe::printf::sqlite3_vmprintf(b"no such constraint: %s", &sqliters_vdbe::pf![z], limit) {
                Ok(b) => FuncOutcome::Error(String::from_utf8_lossy(&b).into_owned()),
                Err(_) => FuncOutcome::ErrorCode(7),
            }
        } else {
            // SQLite follows postgres in that a DROP NOT NULL on a column that is not NOT NULL
            // is not an error. So just return the original SQL here.
            FuncOutcome::Text(z_sql_s.to_owned())
        }
    } else {
        // Figure out if an extra space should be inserted after the constraint is removed.
        // And if an additional comma preceding the constraint should be removed.
        let mut i_end = i_end as usize;
        let mut z_space = " ";
        i_end += get_whitespace(z_sql, i_end);
        let t = get_token(z_sql, i_end).1;
        if t == TK_RP || t == TK_COMMA {
            z_space = "";
            if i_start > 0 && z_sql[i_start - 1] == b',' {
                i_start -= 1;
            }
        }
        // alter.c:2930 zNew = sqlite3MPrintf(db, "%.*s%s%s", iStart, zSql, zSpace, &zSql[iEnd]);
        // sqlite3_result_text(ctx, zNew, -1, SQLITE_DYNAMIC): a TOOBIG result is NULL, so the result is NULL
        match sqliters_vdbe::printf::sqlite3_vmprintf(
            b"%.*s%s%s",
            &sqliters_vdbe::pf![i_start as i64, z_sql[..i_start.min(z_sql.len())].to_vec(), z_space, z_sql[i_end.min(z_sql.len())..].to_vec()],
            limit,
        ) {
            Ok(out) => FuncOutcome::Text(String::from_utf8_lossy(&out).into_owned()),
            Err(e) if e == sqliters_vdbe::printf::ACC_NOMEM => FuncOutcome::ErrorCode(7),
            Err(_) => FuncOutcome::Null,
        }
    }
}

/// `addConstraintFunc(ctx, NotUsed, argv)`: the internal SQL function
///
///     sqlite_add_constraint(SQL, CONSTRAINT-TEXT, ICOL)
///
/// SQL is a CREATE TABLE statement. Return a modified version of SQL that adds CONSTRAINT-TEXT
/// at the end of the ICOL-th column definition (the left-most column definition is 0; a
/// negative ICOL adds a table constraint).
pub fn sqlite_add_constraint(argv: &[FuncArg], limit: usize) -> FuncOutcome {
    let z_sql_s = argv[0].text.clone().unwrap_or_default();
    let z_cons = argv[1].text.clone().unwrap_or_default();
    let i_col = argv[2].int as i32;
    let z_sql = z_sql_s.as_bytes();
    if argv[0].text.is_none() {
        // skipCreateTable(): "if( zSql==0 ) return SQLITE_ERROR;" (no result: NULL)
        return FuncOutcome::Null;
    }
    let mut i_off = match skip_create_table(z_sql) {
        Ok(o) => o,
        Err(e) => return e,
    };
    let mut t = 0u8;
    let mut ii = 0;
    while ii <= i_col || (i_col < 0 && t != TK_RP) {
        // (the token type is read only after the loop below sets it again)
        i_off += constraint_token(z_sql, i_off).0;
        loop {
            let (n_tok, tt) = constraint_token(z_sql, i_off);
            t = tt;
            if t == TK_COMMA || t == TK_RP {
                break;
            }
            if t == TK_ILLEGAL {
                return FuncOutcome::ErrorCode(SQLITE_CORRUPT);
            }
            i_off += n_tok;
        }
        ii += 1;
    }

    i_off += get_whitespace(z_sql, i_off);

    // alter.c:2975-2979: pNew = sqlite3_str_new(db) (mxAlloc = LIMIT_LENGTH); append(zSql, iOff); append(","); appendf(" %s%s");
    // sqlite3_result_str(ctx, pNew, SQLITE_FINISH): a TOOBIG accumulator is sqlite3_result_error_toobig()
    let mut acc = sqliters_vdbe::printf::StrAccum::str_new(Some(limit));
    acc.append(&z_sql[..i_off.min(z_sql.len())]);
    if i_col < 0 {
        acc.append(b",");
    }
    sqliters_vdbe::printf::str_vappendf(
        &mut acc,
        b" %s%s",
        &sqliters_vdbe::pf![z_cons.as_bytes().to_vec(), z_sql[i_off.min(z_sql.len())..].to_vec()],
    );
    match acc.finish() {
        Ok(out) => FuncOutcome::Text(String::from_utf8_lossy(&out).into_owned()),
        Err(e) => FuncOutcome::ErrorCode(i32::from(e)),
    }
}

/// `findConstraintFunc(ctx, NotUsed, argv)`: the internal SQL function
///
///     sqlite_find_constraint(SQL, CONSTRAINT-NAME)
///
/// returns true if SQL is a CREATE TABLE that contains a constraint named CONSTRAINT-NAME, or
/// false otherwise.
pub fn sqlite_find_constraint(argv: &[FuncArg]) -> FuncOutcome {
    let (Some(z_sql_s), Some(z_cons)) = (argv[0].text.as_deref(), argv[1].text.as_deref()) else {
        return FuncOutcome::Null;
    };
    let z_sql = z_sql_s.as_bytes();
    let mut i_off = 0;
    let mut t = 0u8;
    while t != TK_LP && t != TK_ILLEGAL {
        let (n, tt) = get_token(z_sql, i_off);
        i_off += n;
        t = tt;
    }
    loop {
        let (n, tt) = constraint_token(z_sql, i_off);
        i_off += n;
        t = tt;
        if t == TK_CONSTRAINT {
            i_off += get_whitespace(z_sql, i_off);
            let (n_tok, tq) = constraint_token(z_sql, i_off);
            if !quoted_compare(tq, &z_sql[i_off..(i_off + n_tok).min(z_sql.len())], z_cons) {
                return FuncOutcome::Int(1);
            }
        } else if t == TK_ILLEGAL {
            break;
        }
    }
    FuncOutcome::Int(0)
}

/// `failConstraintFunc(ctx, NotUsed, argv)`: the SQL function sqlite_fail(MSG, ERRCODE). It
/// raises an error with message MSG and code ERRCODE: "sqlite3_result_error(ctx, zText, -1);
/// sqlite3_result_error_code(ctx, err);". With ERRCODE 0 no error is raised (isError -1) and
/// the result is the text.
pub fn sqlite_fail(argv: &[FuncArg]) -> FuncOutcome {
    let z_text = argv[0].text.clone().unwrap_or_default();
    let err = argv[1].int as i32;
    if err == 0 {
        return FuncOutcome::Text(z_text);
    }
    FuncOutcome::ErrorWith(err, z_text)
}
