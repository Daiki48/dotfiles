//! LuaJIT（Lua 5.1）のC APIとの境界。crateの`unsafe`はこのファイルだけに置き、
//! 外には安全な関数だけを公開する。Neovimの機能は、公開APIである`vim.api`・`vim.fn`を
//! Luaから呼ぶ形で使い、Neovim内部のC関数にはリンクしない。
//!
//! このファイルで守る約束:
//! - Luaの関数は必ず`lua_pcall`で呼び、Rustから`lua_error`は呼ばない。pcallの外で使う
//!   API（表やuserdataの作成など）がエラーを送出するのはメモリ不足などに限られる。その場合も
//!   未定義動作にならないよう、宣言は`C-unwind`にしてあり、入口の`extern "C"`でabortする。
//! - RustからLuaへ渡す関数はpanicを捕まえ、結果を`(true, 値)`か`(false, メッセージ)`で返す。
//!   エラーの送出はLua側のwrapper（`H.wrap`）が行う。
//! - metamethodを呼びうるAPI（`lua_getfield`など）は使わず、raw系だけを使う。
//!   スタックを積んだ関数は、入ったときの高さへ戻してから返る。
//! - `lua_State`はメインスレッドでだけ使う。他のスレッドからは状態が見えず、`Error`になる。

#![allow(unsafe_code)]

use std::cell::Cell;
use std::ffi::{c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use super::{Error, Function, Result, Value};

/// LuaJITの`lua_State`。中身には触れない。
#[repr(C)]
pub struct LuaState {
    _private: [u8; 0],
}

type CFunction = unsafe extern "C" fn(*mut LuaState) -> c_int;

const REGISTRY: c_int = -10000;
const GLOBALS: c_int = -10002;
const fn upvalue(i: c_int) -> c_int {
    GLOBALS - i
}

const T_NIL: c_int = 0;
const T_BOOLEAN: c_int = 1;
const T_NUMBER: c_int = 3;
const T_STRING: c_int = 4;
const T_TABLE: c_int = 5;

/// 表を読むときの入れ子の上限。これより深い値は`Nil`として扱う。
const MAX_DEPTH: usize = 32;
/// 1回に読む値の数の上限。共有・循環する表を読み続けないよう、超えた分は`Nil`として扱う。
const MAX_NODES: usize = 100_000;

// Neovim本体が公開しているLuaJITのシンボル。cdylibを読み込んだときに解決される。
// LuaJITのエラーはunwindで伝わるため`C-unwind`で宣言する。
unsafe extern "C-unwind" {
    fn lua_gettop(l: *mut LuaState) -> c_int;
    fn lua_settop(l: *mut LuaState, idx: c_int);
    fn lua_checkstack(l: *mut LuaState, n: c_int) -> c_int;
    fn lua_type(l: *mut LuaState, idx: c_int) -> c_int;
    fn lua_toboolean(l: *mut LuaState, idx: c_int) -> c_int;
    fn lua_tonumber(l: *mut LuaState, idx: c_int) -> f64;
    fn lua_tolstring(l: *mut LuaState, idx: c_int, len: *mut usize) -> *const c_char;
    fn lua_touserdata(l: *mut LuaState, idx: c_int) -> *mut c_void;
    fn lua_pushnil(l: *mut LuaState);
    fn lua_pushboolean(l: *mut LuaState, b: c_int);
    fn lua_pushnumber(l: *mut LuaState, n: f64);
    fn lua_pushlstring(l: *mut LuaState, s: *const c_char, len: usize);
    fn lua_pushcclosure(l: *mut LuaState, f: CFunction, n: c_int);
    fn lua_pushthread(l: *mut LuaState) -> c_int;
    fn lua_createtable(l: *mut LuaState, narr: c_int, nrec: c_int);
    fn lua_rawget(l: *mut LuaState, idx: c_int);
    fn lua_rawset(l: *mut LuaState, idx: c_int);
    fn lua_rawgeti(l: *mut LuaState, idx: c_int, n: c_int);
    fn lua_rawseti(l: *mut LuaState, idx: c_int, n: c_int);
    fn lua_next(l: *mut LuaState, idx: c_int) -> c_int;
    fn lua_newuserdata(l: *mut LuaState, size: usize) -> *mut c_void;
    fn lua_setmetatable(l: *mut LuaState, idx: c_int) -> c_int;
    fn lua_getmetatable(l: *mut LuaState, idx: c_int) -> c_int;
    fn lua_rawequal(l: *mut LuaState, a: c_int, b: c_int) -> c_int;
    fn lua_pcall(l: *mut LuaState, nargs: c_int, nresults: c_int, errfunc: c_int) -> c_int;
    fn luaL_loadbuffer(
        l: *mut LuaState,
        buf: *const c_char,
        size: usize,
        name: *const c_char,
    ) -> c_int;
    fn luaL_ref(l: *mut LuaState, t: c_int) -> c_int;
}

/// Luaから使う小さな関数群。Rustはこれらだけを`lua_pcall`で呼ぶ。
const HELPERS: &str = r#"
local api, fn, uv = vim.api, vim.fn, vim.uv or vim.loop
local H = {}
function H.api(name, ...) return api[name](...) end
function H.fn(name, ...) return fn[name](...) end
function H.wrap(f)
  return function(...)
    local ok, v = f(...)
    if not ok then error(v, 0) end
    return v
  end
end
function H.timer_new() return uv.new_timer() end
function H.timer_start(t, first, rep, f) t:start(first, rep, vim.schedule_wrap(f)) end
function H.timer_stop(t) t:stop() end
function H.failed(msg)
  return setmetatable({}, { __index = function() error(msg, 2) end })
end
return H
"#;

/// Rustから呼ぶLuaの関数。
#[derive(Clone, Copy)]
pub enum Helper {
    Api,
    Fn,
    TimerStart,
    TimerStop,
}

/// registryに置いたLuaの値への参照。Neovimの終了時にLuaを触らないよう、解放はしない。
/// 長く使うもの（timer）だけに使う。
pub struct LuaRef(c_int);

#[derive(Clone, Copy)]
struct Refs {
    api: c_int,
    fn_: c_int,
    wrap: c_int,
    timer_new: c_int,
    timer_start: c_int,
    timer_stop: c_int,
    failed: c_int,
    /// Rustの関数を持つuserdataのmetatable（`__gc`で解放する）。
    callback_meta: c_int,
}

thread_local! {
    /// `luaopen_nvim_config`で受け取ったメインの`lua_State`。
    static MAIN: Cell<*mut LuaState> = const { Cell::new(ptr::null_mut()) };
    /// Rustの関数を実行中なら、その呼び出し元の`lua_State`（coroutineの場合がある）。
    static ACTIVE: Cell<*mut LuaState> = const { Cell::new(ptr::null_mut()) };
    static REFS: Cell<Option<Refs>> = const { Cell::new(None) };
}

/// Neovimの`require("nvim_config")`から呼ばれる入口。
#[unsafe(no_mangle)]
pub extern "C" fn luaopen_nvim_config(l: *mut LuaState) -> c_int {
    let opened = catch_unwind(AssertUnwindSafe(|| open(l))).unwrap_or_else(|panic| {
        Err(Error::new(format!(
            "初期化中にpanicしました: {}",
            panic_message(panic.as_ref())
        )))
    });
    if let Err(err) = opened {
        // SAFETY: `l`はLuaから渡された有効な状態で、ここではLuaの関数として呼ばれている。
        unsafe {
            lua_settop(l, 0);
            push_failed(l, &err.to_string());
        }
    }
    1
}

/// 初期化し、モジュールの表だけを積んだ状態で返る。
fn open(l: *mut LuaState) -> Result<()> {
    // SAFETY: `l`はLuaから渡された有効な状態。積んだthreadはすぐに取り除く。
    let is_main = unsafe {
        let main = lua_pushthread(l) == 1;
        lua_settop(l, 0);
        main
    };
    if !is_main {
        return Err(Error::new(
            "nvim_configはメインのLua threadからrequireしてください",
        ));
    }
    MAIN.set(l);
    // SAFETY: メインの状態で、スタックは空。
    let refs = unsafe { load_helpers(l)? };
    REFS.set(Some(refs));
    let module = with_active(l, crate::module)?;
    // SAFETY: 同上。`push`は失敗してもスタックを積んだ分だけに保つ。
    unsafe { push(l, &module, 0) }
}

/// `HELPERS`を読み込み、各関数をregistryに置く。
unsafe fn load_helpers(l: *mut LuaState) -> Result<Refs> {
    let name = c"=nvim_config";
    // SAFETY: 呼び出し元が`l`の有効性を保証する。文字列は長さ付きで渡す。
    unsafe {
        if luaL_loadbuffer(l, HELPERS.as_ptr().cast(), HELPERS.len(), name.as_ptr()) != 0
            || lua_pcall(l, 0, 1, 0) != 0
        {
            let message = read_string(l, -1);
            lua_settop(l, 0);
            return Err(Error::new(format!(
                "Luaの補助関数を読み込めません: {message}"
            )));
        }
        if lua_type(l, -1) != T_TABLE {
            lua_settop(l, 0);
            return Err(Error::new("Luaの補助関数が表を返しませんでした"));
        }
        let field = |key: &str| -> c_int {
            push_str(l, key);
            lua_rawget(l, 1);
            luaL_ref(l, REGISTRY)
        };
        let refs = Refs {
            api: field("api"),
            fn_: field("fn"),
            wrap: field("wrap"),
            timer_new: field("timer_new"),
            timer_start: field("timer_start"),
            timer_stop: field("timer_stop"),
            failed: field("failed"),
            callback_meta: {
                lua_createtable(l, 0, 2);
                push_str(l, "__gc");
                lua_pushcclosure(l, drop_callback, 0);
                lua_rawset(l, -3);
                // `getmetatable`から`__gc`を取り出せないようにする。
                push_str(l, "__metatable");
                lua_pushboolean(l, 0);
                lua_rawset(l, -3);
                luaL_ref(l, REGISTRY)
            },
        };
        lua_settop(l, 0);
        Ok(refs)
    }
}

/// 初期化に失敗したとき、どのfieldを読んでもそのエラーを送出する表を積む。
unsafe fn push_failed(l: *mut LuaState, message: &str) {
    // SAFETY: 呼び出し元が`l`の有効性を保証する。
    unsafe {
        match REFS.get() {
            Some(refs) => {
                lua_rawgeti(l, REGISTRY, refs.failed);
                push_str(l, message);
                if lua_pcall(l, 1, 1, 0) != 0 {
                    lua_settop(l, 0);
                    push_str(l, message);
                }
            }
            None => push_str(l, message),
        }
    }
}

/// Rustの関数を実行する間、`l`を呼び出し先の状態にする。
fn with_active<T>(l: *mut LuaState, f: impl FnOnce() -> T) -> T {
    struct Restore(*mut LuaState);
    impl Drop for Restore {
        fn drop(&mut self) {
            ACTIVE.set(self.0);
        }
    }
    let _restore = Restore(ACTIVE.replace(l));
    f()
}

/// 今使える`lua_State`。メインスレッド以外では状態が無いため`Error`になる。
fn state() -> Result<(*mut LuaState, Refs)> {
    let active = ACTIVE.get();
    let l = if active.is_null() { MAIN.get() } else { active };
    match (l.is_null(), REFS.get()) {
        (false, Some(refs)) => Ok((l, refs)),
        _ => Err(Error::new(
            "Neovimのメインスレッドの外ではNeovim APIを呼べません",
        )),
    }
}

fn helper_ref(refs: &Refs, helper: Helper) -> c_int {
    match helper {
        Helper::Api => refs.api,
        Helper::Fn => refs.fn_,
        Helper::TimerStart => refs.timer_start,
        Helper::TimerStop => refs.timer_stop,
    }
}

/// 補助関数を`lua_pcall`で呼び、最初の戻り値を返す。`target`は最初の引数として渡す。
pub fn call(helper: Helper, target: Option<&LuaRef>, args: &[Value]) -> Result<Value> {
    let (l, refs) = state()?;
    // SAFETY: `l`はメインスレッドの有効な状態。積んだ分は最後に`top`へ戻す。
    unsafe {
        let top = lua_gettop(l);
        let result = (|| {
            reserve(l, args.len() + 2)?;
            lua_rawgeti(l, REGISTRY, helper_ref(&refs, helper));
            let mut nargs = 0;
            if let Some(target) = target {
                lua_rawgeti(l, REGISTRY, target.0);
                nargs += 1;
            }
            for arg in args {
                push(l, arg, 0)?;
                nargs += 1;
            }
            if lua_pcall(l, nargs, 1, 0) != 0 {
                return Err(Error::new(read_string(l, -1)));
            }
            Ok(read(l, -1, 0, &mut { MAX_NODES }))
        })();
        lua_settop(l, top);
        result
    }
}

/// 新しいlibuvのtimerを作り、registryに置く。
pub fn new_timer() -> Result<LuaRef> {
    let (l, refs) = state()?;
    // SAFETY: `l`はメインスレッドの有効な状態。積んだ分は最後に`top`へ戻す。
    unsafe {
        let top = lua_gettop(l);
        reserve(l, 2)?;
        lua_rawgeti(l, REGISTRY, refs.timer_new);
        let result = if lua_pcall(l, 0, 1, 0) == 0 {
            Ok(LuaRef(luaL_ref(l, REGISTRY)))
        } else {
            Err(Error::new(read_string(l, -1)))
        };
        lua_settop(l, top);
        result
    }
}

unsafe fn reserve(l: *mut LuaState, n: usize) -> Result<()> {
    let n = c_int::try_from(n.saturating_add(4)).unwrap_or(c_int::MAX);
    // SAFETY: 呼び出し元が`l`の有効性を保証する。
    if unsafe { lua_checkstack(l, n) } == 0 {
        return Err(Error::new("Luaのスタックを確保できません"));
    }
    Ok(())
}

unsafe fn push_str(l: *mut LuaState, s: &str) {
    // SAFETY: 長さ付きで渡すため、NUL終端は要らない。Luaが内容を複製する。
    unsafe { lua_pushlstring(l, s.as_ptr().cast(), s.len()) }
}

/// 値を1つ積む。失敗したときは何も積まずに返る。
unsafe fn push(l: *mut LuaState, value: &Value, depth: usize) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(Error::new("Luaへ渡す値の入れ子が深すぎます"));
    }
    // SAFETY: 呼び出し元が`l`の有効性を保証する。表へは直前に積んだkeyと値だけをraw setする。
    unsafe {
        reserve(l, 3)?;
        match value {
            Value::Nil => lua_pushnil(l),
            Value::Bool(b) => lua_pushboolean(l, c_int::from(*b)),
            Value::Int(n) => lua_pushnumber(l, *n as f64),
            Value::Float(n) => lua_pushnumber(l, *n),
            Value::Str(s) => push_str(l, s),
            Value::List(items) => {
                lua_createtable(l, c_int::try_from(items.len()).unwrap_or(0), 0);
                for (i, item) in items.iter().enumerate() {
                    if let Err(err) = push(l, item, depth + 1) {
                        lua_settop(l, -2);
                        return Err(err);
                    }
                    lua_rawseti(l, -2, c_int::try_from(i + 1).unwrap_or(c_int::MAX));
                }
            }
            Value::Dict(pairs) => {
                lua_createtable(l, 0, c_int::try_from(pairs.len()).unwrap_or(0));
                for (key, item) in pairs {
                    push_str(l, key);
                    if let Err(err) = push(l, item, depth + 1) {
                        lua_settop(l, -3);
                        return Err(err);
                    }
                    lua_rawset(l, -3);
                }
            }
            Value::Func(func) => push_function(l, func)?,
        }
    }
    Ok(())
}

/// Rustの関数を、`H.wrap`で包んだLuaの関数として積む。
unsafe fn push_function(l: *mut LuaState, func: &Function) -> Result<()> {
    let refs = REFS
        .get()
        .ok_or_else(|| Error::new("nvim_configが初期化されていません"))?;
    // SAFETY: userdataには`Box<Function>`のポインタだけを置き、`drop_callback`で1回だけ解放する。
    unsafe {
        reserve(l, 4)?;
        lua_rawgeti(l, REGISTRY, refs.wrap);
        let slot = lua_newuserdata(l, size_of::<*mut Function>()).cast::<*mut Function>();
        slot.write_unaligned(Box::into_raw(Box::new(func.clone())));
        lua_rawgeti(l, REGISTRY, refs.callback_meta);
        lua_setmetatable(l, -2);
        lua_pushcclosure(l, call_callback, 1);
        if lua_pcall(l, 1, 1, 0) != 0 {
            let message = read_string(l, -1);
            lua_settop(l, -2);
            return Err(Error::new(message));
        }
    }
    Ok(())
}

/// Luaから呼ばれるRustの関数の入口。`(true, 値)`か`(false, メッセージ)`を返す。
unsafe extern "C" fn call_callback(l: *mut LuaState) -> c_int {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: upvalueは`push_function`が置いたuserdataで、`drop_callback`の後は空になる。
        let func = unsafe {
            let slot = lua_touserdata(l, upvalue(1)).cast::<*mut Function>();
            if slot.is_null() || slot.read_unaligned().is_null() {
                return Err(Error::new("解放済みの関数が呼ばれました"));
            }
            (*slot.read_unaligned()).clone()
        };
        // SAFETY: 引数は呼び出し元が積んだもので、読むだけでスタックは変えない。
        let mut budget = MAX_NODES;
        let args = unsafe {
            (1..=lua_gettop(l))
                .map(|i| read(l, i, 0, &mut budget))
                .collect()
        };
        with_active(l, || func.call(args))
    }));
    let result = match outcome {
        Ok(result) => result,
        Err(panic) => Err(Error::new(format!(
            "panicしました: {}",
            panic_message(panic.as_ref())
        ))),
    };
    // SAFETY: 引数を捨て、戻り値の2つだけを積む。
    unsafe {
        lua_settop(l, 0);
        let pushed = match &result {
            Ok(value) => {
                lua_pushboolean(l, 1);
                push(l, value, 0)
            }
            Err(_) => Ok(()),
        };
        if let Err(err) = result.and(pushed) {
            lua_settop(l, 0);
            lua_pushboolean(l, 0);
            push_str(l, &err.to_string());
        }
    }
    2
}

/// userdataの`__gc`。持っていたRustの関数を解放する。
unsafe extern "C" fn drop_callback(l: *mut LuaState) -> c_int {
    let Some(refs) = REFS.get() else {
        return 0;
    };
    // SAFETY: 引数がこのmetatableを持つuserdataであることを確かめてから読む。
    // 解放後は空のポインタを書き込み、二重に解放しない。
    unsafe {
        let top = lua_gettop(l);
        let ours = lua_getmetatable(l, 1) != 0 && {
            lua_rawgeti(l, REGISTRY, refs.callback_meta);
            lua_rawequal(l, -1, -2) != 0
        };
        lua_settop(l, top);
        if !ours {
            return 0;
        }
        let slot = lua_touserdata(l, 1).cast::<*mut Function>();
        if !slot.is_null() {
            let func = slot.read_unaligned();
            slot.write_unaligned(ptr::null_mut());
            if !func.is_null() {
                let _ = catch_unwind(AssertUnwindSafe(|| drop(Box::from_raw(func))));
            }
        }
    }
    0
}

/// スタックの文字列を読む。文字列でなければ型名の代わりに説明を返す。
unsafe fn read_string(l: *mut LuaState, idx: c_int) -> String {
    // SAFETY: 呼び出し元が`l`と`idx`の有効性を保証する。
    match unsafe { read(l, idx, 0, &mut { MAX_NODES }) } {
        Value::Str(s) => s,
        other => format!("Luaのエラー: {other:?}"),
    }
}

/// スタックの値を読む。関数やuserdataは`Nil`として扱う。スタックは変えない。
unsafe fn read(l: *mut LuaState, idx: c_int, depth: usize, budget: &mut usize) -> Value {
    // SAFETY: 呼び出し元が`l`と`idx`の有効性を保証する。`lua_tolstring`は文字列にだけ使う
    // （数値に使うとその場で文字列へ変わり、`lua_next`を壊すため）。
    if *budget == 0 {
        return Value::Nil;
    }
    *budget -= 1;
    unsafe {
        match lua_type(l, idx) {
            T_NIL => Value::Nil,
            T_BOOLEAN => Value::Bool(lua_toboolean(l, idx) != 0),
            T_NUMBER => {
                let n = lua_tonumber(l, idx);
                if n.fract() == 0.0 && n.abs() < 9.0e15 {
                    Value::Int(n as i64)
                } else {
                    Value::Float(n)
                }
            }
            T_STRING => {
                let mut len = 0;
                let p = lua_tolstring(l, idx, &mut len);
                if p.is_null() {
                    Value::Nil
                } else {
                    let bytes = std::slice::from_raw_parts(p.cast::<u8>(), len);
                    Value::Str(String::from_utf8_lossy(bytes).into_owned())
                }
            }
            T_TABLE if depth < MAX_DEPTH && lua_checkstack(l, 4) != 0 => {
                read_table(l, idx, depth, budget)
            }
            _ => Value::Nil,
        }
    }
}

/// 表を読む。keyが1からの連番だけなら`List`、それ以外は文字列keyの`Dict`にする。
unsafe fn read_table(l: *mut LuaState, idx: c_int, depth: usize, budget: &mut usize) -> Value {
    // SAFETY: 呼び出し元が`l`と`idx`（表）の有効性を保証する。`lua_next`のkeyは読むだけで変えない。
    unsafe {
        let top = lua_gettop(l);
        let table = if idx < 0 { top + idx + 1 } else { idx };
        let mut indexed = Vec::new();
        let mut named = Vec::new();
        lua_pushnil(l);
        while lua_next(l, table) != 0 {
            let value = read(l, -1, depth + 1, budget);
            match lua_type(l, -2) {
                T_NUMBER => indexed.push((lua_tonumber(l, -2), value)),
                T_STRING => {
                    if let Value::Str(key) = read(l, -2, depth + 1, budget) {
                        named.push((key, value));
                    }
                }
                _ => {}
            }
            lua_settop(l, -2);
        }
        lua_settop(l, top);
        if named.is_empty() {
            indexed.sort_by(|a, b| a.0.total_cmp(&b.0));
            let sequential = indexed
                .iter()
                .enumerate()
                .all(|(i, (key, _))| *key == (i + 1) as f64);
            if sequential {
                return Value::List(indexed.into_iter().map(|(_, v)| v).collect());
            }
        }
        named.extend(
            indexed
                .into_iter()
                .map(|(key, value)| (format!("{key}"), value)),
        );
        Value::Dict(named)
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "不明なpanic".to_string())
}
