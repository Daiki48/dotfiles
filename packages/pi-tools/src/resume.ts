// /resume は Pi の組み込みコマンド。作業場も切り替えるため、一覧と選択は隔離終了後にホストで行う。
import { appendFileSync } from "node:fs";

export default function (pi) {
  pi.on("session_start", (_, ctx) => {
    ctx.ui.onTerminalInput((data) => {
      if (data !== "\r") return;
      const input = ctx.ui.getEditorText().trim();
      const model = input === "/model" && process.env.PI_LOCAL_MENU;
      if (!model && input !== "/resume") return;
      if (!model && process.env.PI_LOCAL_MENU === "private") {
        ctx.ui.notify("無保存では再開できません", "warning");
        return { consume: true };
      }
      if (!ctx.isIdle()) {
        ctx.ui.notify("応答が終わってから切り替えてください", "warning");
      } else {
        ctx.ui.setEditorText("");
        appendFileSync("/dialog.jsonl", model ? '{"type":"choose_models"}\n' : '{"type":"choose_dialog"}\n');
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
