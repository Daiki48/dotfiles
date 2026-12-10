//! `s`で2文字を入力し、現在のウィンドウに見えている一致箇所へラベルで移動する。
//!
//! ラベルは2文字を打ち終えた後にだけ受け付けるので、パターンの続きと取り違えない。
//! 一致が1件なら即座に移動し、ラベル以外のキーやEscで何もせずに終わる。

mod model;

use crate::nvim::{
    self, Buffer, Keymap, Result, Value, Window, call_function, create_namespace, dict, echo_err,
    set_keymap,
};
use model::{Position, Selection};

const PATTERN_LEN: usize = 2;
const LABEL_HL: &str = "JumpLabel";
const NAMESPACE: &str = "nvim_config_jump";

pub fn setup() -> Result<()> {
    let keymap = Keymap::new()
        .noremap()
        .silent()
        .desc("2文字でジャンプ")
        .callback(|| {
            if let Err(err) = jump() {
                echo_err(&format!("Jump: {err}"));
            }
        });
    for mode in ["n", "v", "o"] {
        set_keymap(mode, "s", "", &keymap)?;
    }
    Ok(())
}

fn jump() -> Result<()> {
    // colorschemeの`:hi clear`で消えるため、毎回定義する。既存の定義は上書きしない。
    exec(&format!(
        "highlight default {LABEL_HL} guifg=#1e1e2e guibg=#ff79c6 gui=bold ctermfg=black ctermbg=magenta cterm=bold"
    ))?;
    let ns = create_namespace(NAMESPACE)?;
    let buf = Buffer::current();
    let result = run(buf, ns);
    let _ = buf.clear_namespace(ns);
    let message = match &result {
        Ok(Some(message)) => *message,
        _ => "",
    };
    let _ = echo(message);
    result.map(|_| ())
}

/// 移動しなかった理由があれば返す。
fn run(buf: Buffer, ns: i64) -> Result<Option<&'static str>> {
    let mut pattern = Vec::with_capacity(PATTERN_LEN);
    while pattern.len() < PATTERN_LEN {
        prompt(&pattern)?;
        match read_char() {
            Some(c) => pattern.push(c),
            None => return Ok(None),
        }
    }

    let win = Window::current();
    let (line, col) = win.cursor()?;
    let cursor = Position { line, col };
    let lines = visible_lines(buf)?;
    let mut matches: Vec<Position> =
        model::find_matches(lines.iter().map(|(l, s)| (*l, s.as_str())), &pattern)
            .into_iter()
            .filter(|&p| p != cursor && on_screen(p))
            .collect();
    model::sort_by_distance(&mut matches, cursor);

    match matches.as_slice() {
        [] => return Ok(Some("Jump: 一致する場所がありません")),
        [only] => {
            goto(win, *only)?;
            return Ok(None);
        }
        _ => {}
    }

    let labels: Vec<char> = model::LABELS.chars().collect();
    let assigned = model::assign_labels(matches.len(), &labels);
    let targets: Vec<(Position, Vec<char>)> = matches.into_iter().zip(assigned).collect();
    let mut shown: Vec<usize> = (0..targets.len()).collect();
    let mut typed = Vec::new();
    loop {
        draw(buf, ns, &targets, &shown, typed.len())?;
        prompt(&pattern)?;
        let Some(c) = read_char() else {
            return Ok(None);
        };
        typed.push(c);
        match model::select(&targets, &typed) {
            Selection::Jump(p) => {
                goto(win, p)?;
                return Ok(None);
            }
            Selection::Narrowed(rest) => shown = rest,
            Selection::None => return Ok(None),
        }
    }
}

/// 1文字読む。Esc・制御文字・特殊キー・割り込みは`None`。
fn read_char() -> Option<char> {
    let key = call_function::<String>("getcharstr", []).ok()?;
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !c.is_control() && c != char::REPLACEMENT_CHARACTER => Some(c),
        _ => None,
    }
}

fn prompt(pattern: &[char]) -> Result<()> {
    let typed: String = pattern.iter().collect();
    exec(&format!(
        "redraw | echohl Question | echon 'jump: ' | echohl None | echon {}",
        quote(&typed)
    ))?;
    Ok(())
}

/// メッセージ欄に表示する。空文字列なら表示を消す。
fn echo(message: &str) -> Result<()> {
    exec(&format!("echo {}", quote(message)))?;
    Ok(())
}

fn exec(cmd: &str) -> Result<()> {
    nvim::exec(cmd)
}

/// Vimscriptの単一引用符の文字列にする。
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// 現在のウィンドウに表示されている行。閉じた折りたたみの中は除く。
fn visible_lines(buf: Buffer) -> Result<Vec<(usize, String)>> {
    let top = call_function::<i64>("line", ["w0".into()])?;
    let bottom = call_function::<i64>("line", ["w$".into()])?;
    if top <= 0 || bottom < top {
        return Ok(Vec::new());
    }
    let texts = buf.line_range(top - 1, bottom)?;
    let (top, bottom) = (top as usize, bottom as usize);
    let mut lines = Vec::with_capacity(texts.len());
    let mut line = top;
    while line <= bottom {
        let fold_end = call_function::<i64>("foldclosedend", [line.into()])?;
        if fold_end > 0 {
            line = fold_end as usize + 1;
            continue;
        }
        lines.push((line, texts[line - top].clone()));
        line += 1;
    }
    Ok(lines)
}

/// 画面に映っている位置か。`nowrap`の横スクロールや折り返しで隠れた一致を除く。
fn on_screen(p: Position) -> bool {
    call_function::<Value>("screenpos", [0.into(), p.line.into(), (p.col + 1).into()])
        .ok()
        .and_then(|pos| match pos.get("row") {
            Some(Value::Int(row)) => Some(*row),
            _ => None,
        })
        .is_some_and(|row| row > 0)
}

fn draw(
    buf: Buffer,
    ns: i64,
    targets: &[(Position, Vec<char>)],
    shown: &[usize],
    typed: usize,
) -> Result<()> {
    buf.clear_namespace(ns)?;
    for &i in shown {
        let (p, label) = &targets[i];
        let rest: String = label[typed..].iter().collect();
        let opts = dict([
            ("virt_text", vec![vec![rest, LABEL_HL.to_owned()]].into()),
            ("virt_text_pos", "overlay".into()),
            ("priority", i64::from(u16::MAX).into()),
        ]);
        nvim::api::<i64>(
            "nvim_buf_set_extmark",
            [
                buf.into(),
                ns.into(),
                (p.line - 1).into(),
                p.col.into(),
                opts,
            ],
        )?;
    }
    Ok(())
}

/// Normalモードではjumplistに残してから移動する。Visual・Operator-pendingは移動だけ。
fn goto(win: Window, p: Position) -> Result<()> {
    let mode = call_function::<String>("mode", [1.into()])?;
    if mode == "n" {
        exec("normal! m'")?;
    }
    win.set_cursor(p.line, p.col)?;
    Ok(())
}
