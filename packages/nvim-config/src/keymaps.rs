use crate::nvim::{Keymap, Result, set_keymap};

pub fn setup() -> Result<()> {
    let quiet = Keymap::new().noremap().silent();
    let plain = Keymap::new().noremap();

    set_keymap("n", "<C-l>", "<cmd>bnext<cr>", &quiet)?;
    set_keymap("n", "<C-h>", "<cmd>bprevious<cr>", &quiet)?;
    set_keymap("n", "<C-q>", "<cmd>bd<cr>", &plain)?;
    set_keymap("n", "<C-a>", "<C-v>", &plain)?;
    set_keymap("x", "<C-a>", "<C-v>", &plain)?;

    Ok(())
}
