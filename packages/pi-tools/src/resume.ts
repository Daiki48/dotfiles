// /resume は Pi の組み込みコマンド。作業場も切り替えるため、一覧と選択は隔離終了後にホストで行う。
import { appendFileSync } from "node:fs";

export default function (pi) {
  pi.on("session_start", (_, ctx) => {
    ctx.ui.onTerminalInput((data) => {
      if (data !== "\r" || ctx.ui.getEditorText().trim() !== "/resume") return;
      if (!ctx.isIdle()) {
        ctx.ui.notify("応答が終わってから切り替えてください", "warning");
      } else {
        ctx.ui.setEditorText("");
        appendFileSync("/dialog.jsonl", '{"type":"choose_dialog"}\n');
        ctx.shutdown();
      }
      return { consume: true };
    });
  });
  pi.on("session_before_switch", (_, ctx) => {
    ctx.ui.notify("新しい作業は :PiNew で開始してください", "warning");
    return { cancel: true };
  });
}
