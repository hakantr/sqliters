/*
** Dump the SQL functions of an SQLite build, in the order sqlite3FindFunction() and
** PRAGMA function_list walk them:
**
**   B|name|nArg|funcFlags|userData|hasFinalize|hasValue   sqlite3BuiltinFunctions
**   D|...                                                 db->aFunc of a new connection
**
** userData is SQLITE_PTR_TO_INT(pUserData), or -1 when it is a real pointer.
**
** Build (from the repository root, with the reference amalgamation and the options of the
** reference CLI, docs/REFERANS_C.md):
**
**   B=sqlite/bld
**   gcc -O0 -DSQLITE_ENABLE_FTS5 -DSQLITE_ENABLE_RTREE -DSQLITE_ENABLE_DBSTAT_VTAB \
**       -DSQLITE_ENABLE_MATH_FUNCTIONS -I$B tools/funcdump.c -lm -o target/funcdump
**   target/funcdump | python3 tools/gen_funcs.py "<version>" \
**       > crates/sqliters-codegen/src/builtin_funcs.rs
*/
#include "sqlite3.c"

static void dumpChain(const char *zKind, FuncDef *p){
  for(; p; p=p->pNext){
    sqlite3_uint64 u = (sqlite3_uint64)(uptr)p->pUserData;
    long long iUser = u<0x100000 ? (long long)u : -1;
    printf("%s|%s|%d|0x%08x|%lld|%d|%d\n", zKind, p->zName, p->nArg,
           (unsigned)p->funcFlags, iUser, p->xFinalize!=0, p->xValue!=0);
  }
}

int main(void){
  sqlite3 *db = 0;
  int i;
  HashElem *j;
  if( sqlite3_open(":memory:", &db)!=SQLITE_OK ) return 1;
  for(i=0; i<SQLITE_FUNC_HASH_SZ; i++){
    FuncDef *p;
    for(p=sqlite3BuiltinFunctions.a[i]; p; p=p->u.pHash){
      dumpChain("B", p);
    }
  }
  for(j=sqliteHashFirst(&db->aFunc); j; j=sqliteHashNext(j)){
    dumpChain("D", (FuncDef*)sqliteHashData(j));
  }
  sqlite3_close(db);
  return 0;
}
