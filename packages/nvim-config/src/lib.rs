// Luaとの境界（`unsafe`）は`nvim::lua`だけに閉じ込め、それ以外では使わない。
#![deny(unsafe_code)]

mod filer;
mod finder;
mod harness;
mod jump;
mod keymaps;
mod nvim;
mod options;
mod terminal;

use nvim::{Function, Result, Value, dict};

/// `require("nvim_config")`が返す表。`nvim::lua`の入口から呼ばれる。
fn module() -> Result<Value> {
    let setup = Function::new(|_| -> Result<()> {
        keymaps::setup()?;
        options::setup()?;
        terminal::setup()?;
        harness::setup()?;
        jump::setup()?;
        finder::setup()?;
        filer::setup()?;
        Ok(())
    });
    Ok(dict([
        ("setup", setup.into()),
        ("harness_refresh", Function::unit(harness::refresh).into()),
        (
            "harness_winbar",
            Function::new(|_| Ok::<_, nvim::Error>(harness::winbar())).into(),
        ),
        (
            "harness_post_comment",
            Function::new(|args: Vec<Value>| {
                if let Some(Value::Int(buf)) = args.first() {
                    harness::post_comment(*buf);
                }
                Ok::<_, nvim::Error>(())
            })
            .into(),
        ),
        (
            "finder_finish",
            Function::new(|args: Vec<Value>| {
                if let Some(Value::Int(index)) = args.first() {
                    finder::finish(*index);
                }
                Ok::<_, nvim::Error>(())
            })
            .into(),
        ),
        (
            "finder_locations",
            Function::new(|args: Vec<Value>| {
                if let (Some(Value::Int(token)), Some(Value::List(items))) =
                    (args.first(), args.get(1))
                {
                    finder::receive_locations(*token, items);
                } else if let Some(Value::Int(token)) = args.first() {
                    // 結果が空の表は`Dict`ではなく空の`List`になるが、念のため空として扱う。
                    finder::receive_locations(*token, &[]);
                }
                Ok::<_, nvim::Error>(())
            })
            .into(),
        ),
        (
            "finder_deliver",
            Function::new(|args: Vec<Value>| {
                if let (Some(Value::Int(session)), Some(Value::Int(generation))) =
                    (args.first(), args.get(1))
                {
                    let items = match args.get(2) {
                        Some(Value::List(items)) => items.as_slice(),
                        _ => &[],
                    };
                    finder::deliver_symbols(*session, *generation, items);
                }
                Ok::<_, nvim::Error>(())
            })
            .into(),
        ),
        (
            "finder_select",
            Function::new(|args: Vec<Value>| {
                if let Some(Value::Int(id)) = args.first() {
                    let prompt = args.get(1).and_then(Value::as_str).unwrap_or("Select");
                    let texts = match args.get(2) {
                        Some(Value::List(texts)) => texts.as_slice(),
                        _ => &[],
                    };
                    finder::ui_select(*id, prompt, texts);
                }
                Ok::<_, nvim::Error>(())
            })
            .into(),
        ),
        (
            "harness_winbar_attach",
            Function::unit(harness::winbar_attach).into(),
        ),
    ]))
}
