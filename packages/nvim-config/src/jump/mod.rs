//! `s`で2文字を入力し、現在のウィンドウに見えている一致箇所へラベルで移動する。
//!
//! ラベルは2文字を打ち終えた後にだけ受け付けるので、パターンの続きと取り違えない。
//! 一致が1件なら即座に移動し、ラベル以外のキーやEscで何もせずに終わる。

mod model;

use model::{Position, Selection};
use nvim_oxi::api::opts::{ExecOpts, SetKeymapOpts};
use nvim_oxi::api::types::Mode;
use nvim_oxi::api::{self, Buffer, Window};
use nvim_oxi::conversion::FromObject;
use nvim_oxi::{Array, Dictionary, Object, Result};

const PATTERN_LEN: usize = 2;
const LABEL_HL: &str = "JumpLabel";
const NAMESPACE: &str = "nvim_config_jump";

pub fn setup() -> Result<()> {
    // callbackの参照は1回の登録で消費されるため、モードごとにoptsを作る。
    for mode in [Mode::Normal, Mode::Visual, Mode::OperatorPending] {
        let opts = SetKeymapOpts::builder()
            .noremap(true)
            .silent(true)
            .desc("2文字でジャンプ")
            .callback(|()| {
                if let Err(err) = jump() {
                    api::err_writeln(&format!("Jump: {err}"));
                }
            })
            .build();
        api::set_keymap(mode, "s", "", &opts)?;
    }
    Ok(())
}

fn jump() -> Result<()> {
    // colorschemeの`:hi clear`で消えるため、毎回定義する。既存の定義は上書きしない。
    exec(&format!(
        "highlight default {LABEL_HL} guifg=#1e1e2e guibg=#ff79c6 gui=bold ctermfg=black ctermbg=magenta cterm=bold"
    ))?;
    let ns = api::create_namespace(NAMESPACE);
    let mut buf = api::get_current_buf();
    let result = run(&mut buf, ns);
    let _ = buf.clear_namespace(ns, ..);
    let message = match &result {
        Ok(Some(message)) => *message,
        _ => "",
    };
    let _ = echo(message);
    result.map(|_| ())
}

/// 移動しなかった理由があれば返す。
fn run(buf: &mut Buffer, ns: u32) -> Result<Option<&'static str>> {
    let mut pattern = Vec::with_capacity(PATTERN_LEN);
    while pattern.len() < PATTERN_LEN {
        prompt(&pattern)?;
        match read_char() {
            Some(c) => pattern.push(c),
            None => return Ok(None),
        }
    }

    let mut win = api::get_current_win();
    let (line, col) = win.get_cursor()?;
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
            goto(&mut win, *only)?;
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
                goto(&mut win, p)?;
                return Ok(None);
            }
            Selection::Narrowed(rest) => shown = rest,
            Selection::None => return Ok(None),
        }
    }
}

/// 1文字読む。Esc・制御文字・特殊キー・割り込みは`None`。
fn read_char() -> Option<char> {
    let key = api::call_function::<_, nvim_oxi::String>("getcharstr", Array::new())
        .ok()?
        .to_string_lossy()
        .into_owned();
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

/// メッセージ欄に表示する。`api::echo`はnvim-oxi 0.6とNeovim 0.12の組み合わせで落ちるため使わない。
fn echo(message: &str) -> Result<()> {
    exec(&format!("echo {}", quote(message)))?;
    Ok(())
}

fn exec(cmd: &str) -> Result<()> {
    api::exec2(cmd, &ExecOpts::builder().build())?;
    Ok(())
}

/// Vimscriptの単一引用符の文字列にする。
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// 現在のウィンドウに表示されている行。閉じた折りたたみの中は除く。
fn visible_lines(buf: &Buffer) -> Result<Vec<(usize, String)>> {
    let top = api::call_function::<_, usize>("line", ("w0",))?;
    let bottom = api::call_function::<_, usize>("line", ("w$",))?;
    if top == 0 || bottom < top {
        return Ok(Vec::new());
    }
    let texts: Vec<String> = buf
        .get_lines(top - 1..bottom, false)?
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let mut lines = Vec::with_capacity(texts.len());
    let mut line = top;
    while line <= bottom {
        let fold_end = api::call_function::<_, i64>("foldclosedend", (line as i64,))?;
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
    api::call_function::<_, Dictionary>("screenpos", (0, p.line as i64, p.col as i64 + 1))
        .ok()
        .and_then(|pos| pos.get("row").cloned())
        .and_then(|row| i64::from_object(row).ok())
        .is_some_and(|row| row > 0)
}

fn draw(
    buf: &mut Buffer,
    ns: u32,
    targets: &[(Position, Vec<char>)],
    shown: &[usize],
    typed: usize,
) -> Result<()> {
    buf.clear_namespace(ns, ..)?;
    for &i in shown {
        let (p, label) = &targets[i];
        let rest: String = label[typed..].iter().collect();
        // nvim-oxi 0.6の`SetExtmarkOpts`はNeovim 0.12で`virt_text_pos`が効かず行末に出るため、
        // APIを辞書の引数で直接呼ぶ。
        let opts = Dictionary::from_iter([
            (
                "virt_text",
                Object::from(Array::from_iter([Array::from_iter([
                    rest,
                    LABEL_HL.to_owned(),
                ])])),
            ),
            ("virt_text_pos", Object::from("overlay")),
            ("priority", Object::from(i64::from(u16::MAX))),
        ]);
        api::call_function::<_, i64>(
            "nvim_buf_set_extmark",
            (
                Object::from(buf.clone()),
                Object::from(i64::from(ns)),
                Object::from(p.line as i64 - 1),
                Object::from(p.col as i64),
                Object::from(opts),
            ),
        )?;
    }
    Ok(())
}

/// Normalモードではjumplistに残してから移動する。Visual・Operator-pendingは移動だけ。
fn goto(win: &mut Window, p: Position) -> Result<()> {
    let mode = api::call_function::<_, String>("mode", (1,))?;
    if mode == "n" {
        exec("normal! m'")?;
    }
    win.set_cursor(p.line, p.col)?;
    Ok(())
}
