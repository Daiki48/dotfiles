use crate::nvim::{self, Keymap, Result, call_function, dict, exec, set_keymap};

pub fn setup() -> Result<()> {
    set_keymap(
        "t",
        "<ESC>",
        "<C-\\><C-n>",
        &Keymap::new().noremap().silent(),
    )?;

    nvim::create_user_command("T", dict([("nargs", "*".into())]), |args| {
        exec("vsplit")?;
        exec("wincmd l")?;

        let command_args = args.get("args").and_then(nvim::Value::as_str).unwrap_or("");

        if command_args.is_empty() {
            if call_function::<i64>("has", ["win64".into()])? == 1 {
                exec(r#"terminal "C:\\Program Files\\PowerShell\\7\\pwsh.exe""#)?;
            } else {
                exec("terminal")?;
            }
        } else {
            exec(&format!("terminal {command_args}"))?;
        }

        Ok(())
    })
}
