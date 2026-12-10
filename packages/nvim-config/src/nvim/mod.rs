//! Neovimを操作する安全なAPI。すべて公開APIの`vim.api`・`vim.fn`を経由して呼ぶため、
//! Neovim内部の関数の配置や構造体の変更に追従する必要がない。
//! Luaとの境界（`unsafe`）は`lua`モジュールだけにある。

mod lua;

use std::cell::{Cell, RefCell};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use lua::{Helper, LuaRef};

/// Neovim APIやLuaの呼び出しの失敗。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Luaとやり取りする値。
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<Value>),
    /// keyの順序を保つ連想配列。
    Dict(Vec<(String, Value)>),
    /// Luaへ渡すRustの関数。Luaから受け取った関数は`Nil`になる。
    Func(Function),
}

impl Value {
    /// `Dict`のkeyの値。
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// 連想配列を作る。
pub fn dict<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    Value::Dict(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

impl From<()> for Value {
    fn from((): ()) -> Self {
        Value::Nil
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}

impl From<i64> for Value {
    fn from(n: i64) -> Self {
        Value::Int(n)
    }
}

impl From<i32> for Value {
    fn from(n: i32) -> Self {
        Value::Int(i64::from(n))
    }
}

impl From<usize> for Value {
    fn from(n: usize) -> Self {
        Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::Str(s.to_string())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::Str(s)
    }
}

impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(items: Vec<T>) -> Self {
        Value::List(items.into_iter().map(Into::into).collect())
    }
}

impl From<Function> for Value {
    fn from(f: Function) -> Self {
        Value::Func(f)
    }
}

impl From<Buffer> for Value {
    fn from(buf: Buffer) -> Self {
        Value::Int(i64::from(buf.0))
    }
}

impl From<Window> for Value {
    fn from(win: Window) -> Self {
        Value::Int(i64::from(win.0))
    }
}

/// Luaの値からRustの値への変換。
pub trait FromValue: Sized {
    fn from_value(value: Value) -> Result<Self>;
}

fn mismatch(expected: &str, value: &Value) -> Error {
    Error::new(format!("{expected}を期待しましたが、{value:?}が返りました"))
}

impl FromValue for Value {
    fn from_value(value: Value) -> Result<Self> {
        Ok(value)
    }
}

impl FromValue for () {
    fn from_value(_: Value) -> Result<Self> {
        Ok(())
    }
}

impl FromValue for bool {
    fn from_value(value: Value) -> Result<Self> {
        match value {
            Value::Bool(b) => Ok(b),
            other => Err(mismatch("真偽値", &other)),
        }
    }
}

impl FromValue for i64 {
    fn from_value(value: Value) -> Result<Self> {
        match value {
            Value::Int(n) => Ok(n),
            other => Err(mismatch("整数", &other)),
        }
    }
}

impl FromValue for i32 {
    fn from_value(value: Value) -> Result<Self> {
        let n = i64::from_value(value)?;
        i32::try_from(n).map_err(|_| Error::new(format!("{n}はi32に収まりません")))
    }
}

impl FromValue for String {
    fn from_value(value: Value) -> Result<Self> {
        match value {
            Value::Str(s) => Ok(s),
            other => Err(mismatch("文字列", &other)),
        }
    }
}

impl<T: FromValue> FromValue for Vec<T> {
    fn from_value(value: Value) -> Result<Self> {
        match value {
            Value::List(items) => items.into_iter().map(T::from_value).collect(),
            // 空の表は`List`として読むが、Neovimが`Dict`の形で返す場合もある。
            Value::Dict(pairs) if pairs.is_empty() => Ok(Vec::new()),
            other => Err(mismatch("配列", &other)),
        }
    }
}

/// Luaへ渡すRustの関数。引数はLuaの値の列で、戻り値はLuaへ返す。
#[derive(Clone)]
pub struct Function(Rc<dyn Fn(Vec<Value>) -> Result<Value>>);

impl Function {
    pub fn new<R: Into<Value>>(f: impl Fn(Vec<Value>) -> Result<R> + 'static) -> Self {
        Self(Rc::new(move |args| f(args).map(Into::into)))
    }

    /// 引数も戻り値も使わない関数。
    pub fn unit(f: impl Fn() + 'static) -> Self {
        Self::new(move |_| {
            f();
            Ok(())
        })
    }

    fn call(&self, args: Vec<Value>) -> Result<Value> {
        (self.0)(args)
    }
}

impl fmt::Debug for Function {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Function")
    }
}

impl PartialEq for Function {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// `vim.api`の関数を呼ぶ。
pub fn api<T: FromValue>(name: &str, args: impl IntoIterator<Item = Value>) -> Result<T> {
    let mut all = vec![Value::from(name)];
    all.extend(args);
    T::from_value(lua::call(Helper::Api, None, &all)?)
}

/// `vim.fn`（Vimscriptの関数）を呼ぶ。
pub fn call_function<T: FromValue>(name: &str, args: impl IntoIterator<Item = Value>) -> Result<T> {
    let mut all = vec![Value::from(name)];
    all.extend(args);
    T::from_value(lua::call(Helper::Fn, None, &all)?)
}

/// Exコマンドを実行する。
pub fn exec(cmd: &str) -> Result<()> {
    api("nvim_exec2", [cmd.into(), dict([])])
}

/// メッセージを表示する。履歴には残さない。
pub fn echo(message: &str) {
    let chunks = Value::List(vec![Value::List(vec![message.into()])]);
    let _ = api::<()>("nvim_echo", [chunks, false.into(), dict([])]);
}

/// エラーメッセージを表示する。
pub fn echo_err(message: &str) {
    let chunks = Value::List(vec![Value::List(vec![message.into()])]);
    let _ = api::<()>(
        "nvim_echo",
        [chunks, true.into(), dict([("err", true.into())])],
    );
}

pub fn set_var(name: &str, value: impl Into<Value>) -> Result<()> {
    api("nvim_set_var", [name.into(), value.into()])
}

/// 名前付きのnamespaceを作るか、既にあればそのidを返す。
pub fn create_namespace(name: &str) -> Result<i64> {
    api("nvim_create_namespace", [name.into()])
}

/// optionを設定・取得する範囲。
#[derive(Clone, Copy)]
pub enum Scope {
    /// `:set`と同じ。
    Default,
    /// `:setlocal`と同じ（今のwindow・buffer）。
    Local,
    /// `:setglobal`と同じ。
    Global,
    Buf(Buffer),
    Win(Window),
}

impl Scope {
    fn opts(self) -> Value {
        match self {
            Scope::Default => dict([]),
            Scope::Local => dict([("scope", "local".into())]),
            Scope::Global => dict([("scope", "global".into())]),
            Scope::Buf(buf) => dict([("buf", buf.into())]),
            Scope::Win(win) => dict([("win", win.into())]),
        }
    }
}

pub fn set_option(name: &str, value: impl Into<Value>, scope: Scope) -> Result<()> {
    api(
        "nvim_set_option_value",
        [name.into(), value.into(), scope.opts()],
    )
}

pub fn get_option<T: FromValue>(name: &str, scope: Scope) -> Result<T> {
    api("nvim_get_option_value", [name.into(), scope.opts()])
}

/// keymapの設定。
#[derive(Clone, Default)]
pub struct Keymap {
    noremap: bool,
    silent: bool,
    nowait: bool,
    desc: Option<String>,
    callback: Option<Function>,
}

impl Keymap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn noremap(mut self) -> Self {
        self.noremap = true;
        self
    }

    pub fn silent(mut self) -> Self {
        self.silent = true;
        self
    }

    pub fn nowait(mut self) -> Self {
        self.nowait = true;
        self
    }

    pub fn desc(mut self, desc: &str) -> Self {
        self.desc = Some(desc.to_string());
        self
    }

    pub fn callback(mut self, f: impl Fn() + 'static) -> Self {
        self.callback = Some(Function::unit(f));
        self
    }

    fn opts(&self) -> Value {
        let mut pairs = vec![
            ("noremap".to_string(), self.noremap.into()),
            ("silent".to_string(), self.silent.into()),
            ("nowait".to_string(), self.nowait.into()),
        ];
        if let Some(desc) = &self.desc {
            pairs.push(("desc".to_string(), desc.as_str().into()));
        }
        if let Some(callback) = &self.callback {
            pairs.push(("callback".to_string(), callback.clone().into()));
        }
        Value::Dict(pairs)
    }
}

/// globalなkeymapを設定する。`mode`は`"n"`・`"x"`・`"t"`など。`"v"`はSelectモードも含む。
pub fn set_keymap(mode: &str, lhs: &str, rhs: &str, keymap: &Keymap) -> Result<()> {
    api(
        "nvim_set_keymap",
        [mode.into(), lhs.into(), rhs.into(), keymap.opts()],
    )
}

/// `pattern`に合うbufferで動くautocmdを作る。`f`はNeovimが渡す引数の表（`buf`・`file`など）を
/// 受け取る。`nested`なら、`f`の中のコマンドからもautocmdが動く。
pub fn create_autocmd(
    events: &[&str],
    pattern: &str,
    nested: bool,
    f: impl Fn(&Value) + 'static,
) -> Result<()> {
    let events = Value::List(events.iter().map(|e| Value::from(*e)).collect());
    let callback = Function::new(move |args: Vec<Value>| {
        f(args.first().unwrap_or(&Value::Nil));
        // trueを返すとautocmdが消えるので、何も返さない。
        Ok::<_, Error>(())
    });
    let opts = dict([
        ("pattern", pattern.into()),
        ("nested", nested.into()),
        ("callback", callback.into()),
    ]);
    api::<Value>("nvim_create_autocmd", [events, opts]).map(|_| ())
}

/// ユーザーコマンドを作る。`f`はNeovimが渡す引数の表（`args`など）を受け取る。
pub fn create_user_command(
    name: &str,
    opts: Value,
    f: impl Fn(&Value) -> Result<()> + 'static,
) -> Result<()> {
    let callback = Function::new(move |args: Vec<Value>| f(args.first().unwrap_or(&Value::Nil)));
    api(
        "nvim_create_user_command",
        [name.into(), callback.into(), opts],
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buffer(i32);

impl From<i32> for Buffer {
    fn from(handle: i32) -> Self {
        Self(handle)
    }
}

impl FromValue for Buffer {
    fn from_value(value: Value) -> Result<Self> {
        i32::from_value(value).map(Buffer)
    }
}

impl Buffer {
    pub fn handle(self) -> i32 {
        self.0
    }

    pub fn current() -> Self {
        api("nvim_get_current_buf", []).unwrap_or(Self(0))
    }

    pub fn create(listed: bool, scratch: bool) -> Result<Self> {
        api("nvim_create_buf", [listed.into(), scratch.into()])
    }

    pub fn list() -> Vec<Self> {
        api("nvim_list_bufs", []).unwrap_or_default()
    }

    pub fn is_valid(self) -> bool {
        api("nvim_buf_is_valid", [self.into()]).unwrap_or(false)
    }

    pub fn name(self) -> Result<String> {
        api("nvim_buf_get_name", [self.into()])
    }

    pub fn set_name(self, name: &str) -> Result<()> {
        api("nvim_buf_set_name", [self.into(), name.into()])
    }

    pub fn lines(self) -> Result<Vec<String>> {
        self.line_range(0, -1)
    }

    /// `start`から`end`の手前までの行（0から数え、負の数は末尾から）。
    pub fn line_range(self, start: i64, end: i64) -> Result<Vec<String>> {
        api(
            "nvim_buf_get_lines",
            [self.into(), start.into(), end.into(), false.into()],
        )
    }

    /// namespaceのextmarkなどを全行から消す。
    pub fn clear_namespace(self, ns: i64) -> Result<()> {
        api(
            "nvim_buf_clear_namespace",
            [self.into(), ns.into(), 0.into(), (-1).into()],
        )
    }

    /// 全行を置き換える。
    pub fn set_lines(self, lines: Vec<String>) -> Result<()> {
        api(
            "nvim_buf_set_lines",
            [
                self.into(),
                0.into(),
                (-1).into(),
                true.into(),
                lines.into(),
            ],
        )
    }

    pub fn var<T: FromValue>(self, name: &str) -> Result<T> {
        api("nvim_buf_get_var", [self.into(), name.into()])
    }

    pub fn set_var(self, name: &str, value: impl Into<Value>) -> Result<()> {
        api("nvim_buf_set_var", [self.into(), name.into(), value.into()])
    }

    /// buffer-localなkeymapを設定する。
    pub fn set_keymap(self, mode: &str, lhs: &str, rhs: &str, keymap: &Keymap) -> Result<()> {
        api(
            "nvim_buf_set_keymap",
            [
                self.into(),
                mode.into(),
                lhs.into(),
                rhs.into(),
                keymap.opts(),
            ],
        )
    }

    pub fn set_current(self) -> Result<()> {
        api("nvim_set_current_buf", [self.into()])
    }

    /// extmarkを置く。行・列は0から数え、列はbyteで数える。
    pub fn set_extmark(self, ns: i64, line: usize, col: usize, opts: Value) -> Result<()> {
        api::<Value>(
            "nvim_buf_set_extmark",
            [self.into(), ns.into(), line.into(), col.into(), opts],
        )
        .map(|_| ())
    }

    /// このbufferだけに効くautocmdを作る。`f`の戻り値は使わない（autocmdは消えない）。
    pub fn on(self, events: &[&str], f: impl Fn() + 'static) -> Result<()> {
        let events = Value::List(events.iter().map(|e| Value::from(*e)).collect());
        let opts = dict([
            ("buffer", self.into()),
            ("callback", Function::unit(f).into()),
        ]);
        api::<Value>("nvim_create_autocmd", [events, opts]).map(|_| ())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window(i32);

impl FromValue for Window {
    fn from_value(value: Value) -> Result<Self> {
        i32::from_value(value).map(Window)
    }
}

impl Window {
    pub fn current() -> Self {
        api("nvim_get_current_win", []).unwrap_or(Self(0))
    }

    /// 今のtabpageのwindow。
    pub fn list_in_tab() -> Result<Vec<Self>> {
        api("nvim_tabpage_list_wins", [0.into()])
    }

    pub fn buf(self) -> Result<Buffer> {
        api("nvim_win_get_buf", [self.into()])
    }

    pub fn var<T: FromValue>(self, name: &str) -> Result<T> {
        api("nvim_win_get_var", [self.into(), name.into()])
    }

    pub fn set_var(self, name: &str, value: impl Into<Value>) -> Result<()> {
        api("nvim_win_set_var", [self.into(), name.into(), value.into()])
    }

    pub fn del_var(self, name: &str) -> Result<()> {
        api("nvim_win_del_var", [self.into(), name.into()])
    }

    /// カーソル位置。行は1から、列は0から数える。
    pub fn cursor(self) -> Result<(usize, usize)> {
        let pos: Vec<i64> = api("nvim_win_get_cursor", [self.into()])?;
        match pos.as_slice() {
            [row, col] => Ok((
                usize::try_from(*row).unwrap_or(0),
                usize::try_from(*col).unwrap_or(0),
            )),
            _ => Err(Error::new("カーソル位置を読めません")),
        }
    }

    pub fn set_cursor(self, row: usize, col: usize) -> Result<()> {
        api(
            "nvim_win_set_cursor",
            [self.into(), Value::List(vec![row.into(), col.into()])],
        )
    }

    pub fn set_current(self) -> Result<()> {
        api("nvim_set_current_win", [self.into()])
    }

    /// `buf`を表示するwindowを開く。`config`は`nvim_open_win`の設定。
    pub fn open(buf: Buffer, enter: bool, config: Value) -> Result<Self> {
        api("nvim_open_win", [buf.into(), enter.into(), config])
    }

    pub fn is_valid(self) -> bool {
        api("nvim_win_is_valid", [self.into()]).unwrap_or(false)
    }

    /// windowを閉じる。最後のwindowなど、閉じられない場合は`Error`になる。
    pub fn close(self) -> Result<()> {
        api("nvim_win_close", [self.into(), true.into()])
    }
}

/// 繰り返し動くlibuvのtimer。callbackは次のevent loopで呼ばれるため、Neovim APIを使える。
/// Neovimが終了するまで動き続ける。
pub struct Timer(#[allow(dead_code)] LuaRef);

impl Timer {
    pub fn repeat(period: Duration, f: impl Fn() + 'static) -> Result<Self> {
        let timer = lua::new_timer()?;
        start_timer(&timer, period, Function::unit(f))?;
        Ok(Self(timer))
    }
}

fn start_timer(timer: &LuaRef, period: Duration, callback: Function) -> Result<()> {
    let ms = Value::Int(i64::try_from(period.as_millis()).unwrap_or(i64::MAX));
    lua::call(
        Helper::TimerStart,
        Some(timer),
        &[ms.clone(), ms, callback.into()],
    )
    .map(|_| ())
}

/// 別スレッドの処理の終わりを見張る間隔。処理中の間だけ動く。
const POLL_INTERVAL: Duration = Duration::from_millis(20);

struct Job {
    finished: Arc<AtomicBool>,
    done: Box<dyn FnOnce()>,
}

thread_local! {
    static JOBS: RefCell<Vec<Job>> = const { RefCell::new(Vec::new()) };
    /// 見張り用のtimer。最初の`spawn`で作り、処理が無くなったら止める。
    static POLLER: RefCell<Option<LuaRef>> = const { RefCell::new(None) };
    static POLLING: Cell<bool> = const { Cell::new(false) };
}

/// `work`を別スレッドで実行し、終わったらメインスレッドで`done`を呼ぶ。
/// `lua_State`はメインスレッドでしか触れないため、`work`からNeovim APIは呼べない。
/// `work`がpanicしても、threadを作れなくても`done`は呼ぶ。
pub fn spawn(work: impl FnOnce() + Send + 'static, done: impl FnOnce() + 'static) {
    struct MarkFinished(Arc<AtomicBool>);
    impl Drop for MarkFinished {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let finished = Arc::new(AtomicBool::new(false));
    let mark = MarkFinished(finished.clone());
    let spawned = std::thread::Builder::new().spawn(move || {
        let _mark = mark;
        work();
    });
    if let Err(err) = spawned {
        // threadを作れなければ`work`は動かないが、呼び出し元の後始末のため`done`は呼ぶ。
        echo_err(&format!("nvim_config: threadを作れません: {err}"));
        done();
        return;
    }
    JOBS.with_borrow_mut(|jobs| {
        jobs.push(Job {
            finished,
            done: Box::new(done),
        })
    });
    if let Err(err) = start_polling() {
        echo_err(&format!("nvim_config: 処理の完了を待てません: {err}"));
    }
}

fn start_polling() -> Result<()> {
    if POLLING.get() {
        return Ok(());
    }
    POLLER.with_borrow_mut(|poller| {
        if poller.is_none() {
            *poller = Some(lua::new_timer()?);
        }
        let timer = poller.as_ref().expect("timerは直前に作った");
        start_timer(timer, POLL_INTERVAL, Function::unit(poll))
    })?;
    POLLING.set(true);
    Ok(())
}

/// 終わった処理の`done`を呼び、残りが無ければtimerを止める。
fn poll() {
    // `done`の中で`spawn`できるよう、呼ぶ前に借用を返す。
    let finished: Vec<Job> = JOBS.with_borrow_mut(|jobs| {
        let (finished, running) = std::mem::take(jobs)
            .into_iter()
            .partition(|job| job.finished.load(Ordering::Acquire));
        *jobs = running;
        finished
    });
    // 1つがpanicしても、残りの`done`は呼ぶ。
    for job in finished {
        if catch_unwind(AssertUnwindSafe(job.done)).is_err() {
            echo_err("nvim_config: 完了時の処理がpanicしました");
        }
    }
    if JOBS.with_borrow(Vec::is_empty) && POLLING.get() {
        POLLER.with_borrow(|poller| {
            if let Some(timer) = poller {
                let _ = lua::call(Helper::TimerStop, Some(timer), &[]);
            }
        });
        POLLING.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_value_converts_expected_shapes() {
        assert_eq!(i64::from_value(Value::Int(3)), Ok(3));
        assert_eq!(
            Vec::<i64>::from_value(Value::List(vec![Value::Int(-1), Value::Int(0)])),
            Ok(vec![-1, 0])
        );
        assert_eq!(Vec::<String>::from_value(dict([])), Ok(Vec::new()));
        assert!(String::from_value(Value::Int(1)).is_err());
        assert!(i32::from_value(Value::Int(i64::MAX)).is_err());
    }

    #[test]
    fn dict_keeps_order_and_get_finds_keys() {
        let value = dict([("args", "ls -la".into()), ("bang", false.into())]);
        assert_eq!(value.get("args").and_then(Value::as_str), Some("ls -la"));
        assert_eq!(value.get("bang"), Some(&Value::Bool(false)));
        assert_eq!(value.get("missing"), None);
        assert_eq!(Value::Int(1).get("args"), None);
    }
}
