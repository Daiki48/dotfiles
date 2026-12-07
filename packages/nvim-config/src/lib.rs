use nvim_oxi::{Dictionary, Function, Result};

mod harness;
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
        Ok(())
    };
    Ok(Dictionary::from_iter([
        ("setup", Function::<(), ()>::from_fn(setup)),
        (
            "harness_refresh",
            Function::<(), ()>::from_fn(|()| {
                harness::refresh();
                Ok::<_, nvim_oxi::Error>(())
            }),
        ),
    ]))
}
