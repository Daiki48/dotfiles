use nvim_oxi::{Dictionary, Function, Object, Result};

mod harness;
mod jump;
mod keymaps;
mod options;
mod terminal;

#[nvim_oxi::plugin]
fn nvim_config() -> Result<Dictionary> {
    let setup = |()| -> Result<()> {
        keymaps::setup()?;
        options::setup()?;
        terminal::setup()?;
        harness::setup()?;
        jump::setup()?;
        Ok(())
    };
    Ok(Dictionary::from_iter([
        ("setup", Object::from(Function::<(), ()>::from_fn(setup))),
        (
            "harness_refresh",
            Object::from(Function::<(), ()>::from_fn(|()| {
                harness::refresh();
                Ok::<_, nvim_oxi::Error>(())
            })),
        ),
        (
            "harness_winbar",
            Object::from(Function::<(), String>::from_fn(|()| {
                Ok::<_, nvim_oxi::Error>(harness::winbar())
            })),
        ),
        (
            "harness_post_comment",
            Object::from(Function::<i64, ()>::from_fn(|buf: i64| {
                harness::post_comment(buf);
                Ok::<_, nvim_oxi::Error>(())
            })),
        ),
        (
            "harness_winbar_attach",
            Object::from(Function::<(), ()>::from_fn(|()| {
                harness::winbar_attach();
                Ok::<_, nvim_oxi::Error>(())
            })),
        ),
    ]))
}
