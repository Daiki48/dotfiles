use crate::nvim::{Function, Result, Scope, Value, call_function, dict, exec, set_option, set_var};

pub fn setup() -> Result<()> {
    let opts = Scope::Default;

    exec("autocmd!")?;

    set_var("mapleader", " ")?;

    set_option("encoding", "utf-8", opts)?;
    set_option("fileencoding", "utf-8", opts)?;
    set_option("number", true, opts)?;
    set_option("numberwidth", 8, opts)?;
    set_option("relativenumber", false, opts)?;
    set_option("signcolumn", "yes", opts)?;
    set_option("scrolloff", 10, opts)?;
    set_option("cmdheight", 1, opts)?;
    set_option("inccommand", "split", opts)?;
    set_option("breakindent", true, opts)?;
    set_option("helplang", "ja,en", opts)?;
    set_option("ignorecase", true, opts)?;
    set_option("smartcase", true, opts)?;
    set_option("splitright", true, opts)?;
    set_option("termguicolors", true, opts)?;
    // Zellij + Neovimの組み合わせで描画抜けが発生するため無効化
    set_option("termsync", false, opts)?;
    set_option("hidden", true, opts)?;
    set_option("updatetime", 300, opts)?;
    set_option("tabstop", 2, opts)?;
    set_option("shiftwidth", 2, opts)?;
    set_option("cursorline", true, opts)?;
    set_option("pumblend", 20, opts)?;
    set_option("clipboard", "unnamedplus", opts)?;
    set_option("swapfile", false, opts)?;
    set_option("backup", false, opts)?;
    set_option("wrap", false, opts)?;
    set_option("winborder", "rounded", opts)?;
    set_option("completeopt", "menuone,noselect,popup", opts)?;
    set_option("expandtab", true, opts)?;
    set_option("autoindent", false, opts)?;
    set_option("smartindent", false, opts)?;
    set_option("autoread", true, opts)?;
    set_option("background", "dark", opts)?;

    exec("set wildoptions=pum")?;

    setup_wsl_clipboard()?;

    Ok(())
}

fn setup_wsl_clipboard() -> Result<()> {
    if call_function::<i64>("has", ["wsl".into()])? != 1 {
        return Ok(());
    }
    if call_function::<i64>("executable", ["wl-copy".into()])? == 0 {
        let msg = r#"echohl WarningMsg | echomsg "wl-clipboard not found, clipboard integration won't work" | echohl None"#;
        return exec(msg);
    }
    let paste = |cmd: &'static str| {
        Function::new(move |_| {
            call_function::<Value>("systemlist", [cmd.into(), "".into(), 1.into()])
        })
    };
    let clipboard = dict([
        ("name", "wl-clipboard (wsl)".into()),
        (
            "copy",
            dict([
                ("+", "wl-copy --foreground --type text/plain".into()),
                (
                    "*",
                    "wl-copy --foreground --primary --type text/plain".into(),
                ),
            ]),
        ),
        (
            "paste",
            dict([
                (
                    "+",
                    paste("wl-paste --no-newline | sed -e 's/\\r$//'").into(),
                ),
                (
                    "*",
                    paste("wl-paste --primary --no-newline | sed -e 's/\\r$//'").into(),
                ),
            ]),
        ),
        ("cache_enabled", 1.into()),
    ]);
    set_var("clipboard", clipboard)
}
