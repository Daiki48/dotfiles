//! LSP系pickerと`vim.ui.select`。LSPへの要求はLuaで非同期に送り、結果を
//! `require("nvim_config").finder_*`で受け取る。

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::nvim::{Result, Value, call_function, echo, echo_err};

use super::item::{Action, Item, display_path};
use super::sources::{Gather, Picker, Remote};

/// Lua側の処理。`package.loaded.nvim_config_finder`に置き、`vim.ui.select`を置き換える。
const LUA: &str = r#"(function()
  local M = {}
  -- Rustへ渡す件数の上限。
  local MAX = 5000

  local function items_from(results, method, bufnr)
    local items, seen = {}, {}
    for client_id, res in pairs(results or {}) do
      local client = vim.lsp.get_client_by_id(client_id)
      local result = res.result
      if client and result and not res.err then
        local enc = client.offset_encoding or "utf-16"
        local converted
        if method == "textDocument/documentSymbol" or method == "workspace/symbol" then
          converted = vim.lsp.util.symbols_to_items(result, bufnr, enc)
        else
          if result.uri or result.targetUri then
            result = { result }
          end
          converted = vim.lsp.util.locations_to_items(result, enc)
        end
        for _, item in ipairs(converted) do
          local filename = item.filename or (item.bufnr and vim.api.nvim_buf_get_name(item.bufnr)) or ""
          local key = filename .. ":" .. (item.lnum or 0) .. ":" .. (item.col or 0)
          if not seen[key] and #items < MAX then
            seen[key] = true
            items[#items + 1] = { filename = filename, lnum = item.lnum or 1, col = item.col or 1, text = item.text or "" }
          end
        end
      end
    end
    return items
  end

  function M.has(bufnr, method)
    return #vim.lsp.get_clients({ bufnr = bufnr, method = method }) > 0
  end

  function M.locations(token, method)
    local bufnr = vim.api.nvim_get_current_buf()
    local win = vim.api.nvim_get_current_win()
    if not M.has(bufnr, method) then
      return false
    end
    local cursor = vim.api.nvim_win_get_cursor(win)
    local word = vim.fn.expand("<cword>")
    local file = vim.api.nvim_buf_get_name(bufnr)
    vim.lsp.buf_request_all(bufnr, method, function(client)
      if method == "textDocument/documentSymbol" then
        return { textDocument = vim.lsp.util.make_text_document_params(bufnr) }
      end
      local params = vim.lsp.util.make_position_params(win, client.offset_encoding)
      if method == "textDocument/references" then
        params.context = { includeDeclaration = true }
      end
      return params
    end, function(results)
      local items = items_from(results, method, bufnr)
      if method == "textDocument/references" then
        -- カーソルのある参照（今見ている箇所）は除く。
        local col = cursor[2] + 1
        items = vim.tbl_filter(function(item)
          return not (item.filename == file and item.lnum == cursor[1]
            and col >= item.col and col < item.col + math.max(#word, 1))
        end, items)
      end
      require("nvim_config").finder_locations(token, items)
    end)
    return true
  end

  function M.workspace_symbols(session, generation, bufnr, query)
    vim.lsp.buf_request_all(bufnr, "workspace/symbol", { query = query }, function(results)
      require("nvim_config").finder_deliver(session, generation, items_from(results, "workspace/symbol", bufnr))
    end)
  end

  local callbacks, next_id = {}, 0

  function M.select(items, opts, on_choice)
    opts = opts or {}
    local format = opts.format_item or tostring
    local texts = {}
    for i, item in ipairs(items) do
      texts[i] = (tostring(format(item)):gsub("\n", " "))
    end
    next_id = next_id + 1
    callbacks[next_id] = function(index)
      if index then
        on_choice(items[index], index)
      else
        on_choice(nil, nil)
      end
    end
    local prompt = (opts.prompt or "Select"):gsub(":%s*$", "")
    require("nvim_config").finder_select(next_id, prompt, texts)
  end

  -- 選んだ（`index`）か、選ばずに閉じた（nil）ことを呼び出し元へ返す。1回だけ呼ぶ。
  function M.resolve(id, index)
    local callback = callbacks[id]
    callbacks[id] = nil
    if callback then
      vim.schedule(function()
        callback(index)
      end)
    end
  end

  package.loaded.nvim_config_finder = M
  vim.ui.select = M.select
end)()"#;

/// 候補の表し方。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// `path:行:列: 本文`。1件ならその場所へ移る。
    Location,
    /// `[Kind] 名前 :行`（今のファイルのsymbol）。
    Symbol,
    /// `[Kind] 名前 path:行`（workspaceのsymbol）。
    WorkspaceSymbol,
}

/// 待っている要求。新しい要求を出したら、古い結果は捨てる。
struct Pending {
    token: i64,
    title: String,
    mode: Mode,
}

thread_local! {
    static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) };
    static NEXT_TOKEN: Cell<i64> = const { Cell::new(0) };
}

pub fn setup() -> Result<()> {
    call_function::<Value>("luaeval", [LUA.into()]).map(|_| ())
}

fn lua<T: crate::nvim::FromValue>(expr: &str, args: Vec<Value>) -> Result<T> {
    call_function("luaeval", [expr.into(), Value::List(args)])
}

/// 今のbufferの位置について`method`を要求する。結果は`receive`で受け取る。
pub fn request(method: &str, title: &str, mode: Mode) -> Result<()> {
    let token = NEXT_TOKEN.get() + 1;
    NEXT_TOKEN.set(token);
    PENDING.set(Some(Pending {
        token,
        title: title.to_string(),
        mode,
    }));
    let started: bool = lua(
        "require('nvim_config_finder').locations(_A[1], _A[2])",
        vec![token.into(), method.into()],
    )?;
    if !started {
        PENDING.set(None);
        echo_err(&format!("Finder: {method}に対応するLSPがありません"));
    }
    Ok(())
}

/// workspaceのsymbol。入力のたびにLSPへ問い合わせ、結果は`super::deliver`へ渡る。
pub fn workspace_symbols(origin: i32) -> Result<Picker> {
    let method = "workspace/symbol";
    let has: bool = lua(
        "require('nvim_config_finder').has(_A[1], _A[2])",
        vec![origin.into(), method.into()],
    )?;
    if !has {
        return Err(crate::nvim::Error::new(format!(
            "{method}に対応するLSPがありません"
        )));
    }
    let remote: Remote = Rc::new(move |session: u64, generation: u64, query: &str| {
        let sent = lua::<Value>(
            "require('nvim_config_finder').workspace_symbols(_A[1], _A[2], _A[3], _A[4])",
            vec![
                i64::try_from(session).unwrap_or(0).into(),
                i64::try_from(generation).unwrap_or(0).into(),
                origin.into(),
                query.into(),
            ],
        );
        if let Err(err) = sent {
            echo_err(&format!("Finder: {err}"));
        }
    });
    Ok(Picker {
        title: "LSP Workspace Symbols".to_string(),
        gather: Gather::Remote(remote),
        choice: None,
    })
}

/// Luaから受け取った結果を候補にする。
pub fn items(values: &[Value], mode: Mode) -> Vec<Item> {
    let cwd = call_function::<String>("getcwd", [])
        .map(PathBuf::from)
        .unwrap_or_default();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    values
        .iter()
        .filter_map(|value| to_item(value, mode, &cwd, home.as_deref()))
        .collect()
}

fn int(value: &Value, key: &str) -> Option<usize> {
    match value.get(key)? {
        Value::Int(n) => usize::try_from(*n).ok(),
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Value::Float(f) if *f >= 0.0 => Some(*f as usize),
        _ => None,
    }
}

fn to_item(value: &Value, mode: Mode, cwd: &Path, home: Option<&Path>) -> Option<Item> {
    let filename = value.get("filename")?.as_str()?;
    if filename.is_empty() {
        return None;
    }
    let path = PathBuf::from(filename);
    let line = int(value, "lnum").unwrap_or(1).max(1);
    let col = int(value, "col").unwrap_or(1).max(1);
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let shown = display_path(&path, cwd, home);
    let label = match mode {
        Mode::Location => format!("{shown}:{line}:{col}: {text}"),
        Mode::Symbol => format!("{text} :{line}"),
        Mode::WorkspaceSymbol => format!("{text} {shown}:{line}"),
    };
    Some(Item::new(
        label,
        Action::File {
            path,
            pos: Some((line, col - 1)),
        },
    ))
}

/// `require("nvim_config").finder_locations(token, items)`の入口。
pub fn receive(token: i64, values: &[Value]) {
    let pending = PENDING.with_borrow_mut(|pending| {
        if pending.as_ref().is_some_and(|p| p.token == token) {
            pending.take()
        } else {
            None
        }
    });
    let Some(Pending { title, mode, .. }) = pending else {
        return;
    };
    let items = items(values, mode);
    let result = match (items.len(), mode) {
        (0, _) => {
            echo(&format!("Finder: {title}: 見つかりません"));
            Ok(())
        }
        // 定義などが1つだけなら、選ばずにそこへ移る。
        (1, Mode::Location) => super::jump(items.into_iter().next().map(|i| i.action)),
        _ => super::show(Picker {
            title,
            gather: Gather::Ready(items),
            choice: None,
        }),
    };
    if let Err(err) = result {
        echo_err(&format!("Finder: {err}"));
    }
}

/// `vim.ui.select`の候補を開く。
pub fn select(id: i64, prompt: &str, texts: &[Value]) -> Result<()> {
    let items = texts
        .iter()
        .enumerate()
        .map(|(i, text)| {
            Item::new(
                text.as_str().unwrap_or(""),
                Action::Choice { id, index: i + 1 },
            )
        })
        .collect();
    super::show(Picker {
        title: prompt.to_string(),
        gather: Gather::Ready(items),
        choice: Some(id),
    })
}

/// 選んだ項目（`None`なら選ばずに閉じた）を`vim.ui.select`の呼び出し元へ返す。
pub fn resolve(id: i64, index: Option<usize>) {
    let index = index.map_or(Value::Nil, Value::from);
    if let Err(err) = lua::<Value>(
        "require('nvim_config_finder').resolve(_A[1], _A[2])",
        vec![id.into(), index],
    ) {
        echo_err(&format!("Finder: {err}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nvim::dict;

    #[test]
    fn converts_lsp_items_by_mode() {
        let value = dict([
            ("filename", "/r/src/a.rs".into()),
            ("lnum", 12.into()),
            ("col", 5.into()),
            ("text", "  [Function] main ".into()),
        ]);
        let cwd = Path::new("/r");
        let item = |mode| to_item(&value, mode, cwd, None).unwrap();
        assert_eq!(item(Mode::Location).text, "src/a.rs:12:5: [Function] main");
        assert_eq!(item(Mode::Symbol).text, "[Function] main :12");
        assert_eq!(
            item(Mode::WorkspaceSymbol).text,
            "[Function] main src/a.rs:12"
        );
        assert_eq!(
            item(Mode::Location).action,
            Action::File {
                path: PathBuf::from("/r/src/a.rs"),
                pos: Some((12, 4)),
            }
        );
        let nameless = dict([("filename", "".into()), ("lnum", 1.into())]);
        assert!(to_item(&nameless, Mode::Location, cwd, None).is_none());
    }
}
