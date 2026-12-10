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
            "harness_winbar_attach",
            Function::unit(harness::winbar_attach).into(),
        ),
    ]))
}
