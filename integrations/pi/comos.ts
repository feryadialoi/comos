// ComOS live nudges for pi (DESIGN.md section 8). Copy to ~/.pi/agent/extensions/comos.ts.
//
// While the session is idle, `comos hook --kind pi idle --json` waits for mail; when it
// arrives, the extension sends it as a message that starts a turn, so the agent answers an ask
// without the user typing. When the user starts a turn, `busy` ends the watch and the mail
// waiting by then is added to that turn. The watch is armed again once pi settles.
//
// Needs the comos MCP server attached to the session (`pi mcp add comos -- comos mcp --kind pi`),
// since a hook finds its session through that server. Set COMOS_BIN if comos is not on PATH.

import { spawn, type ChildProcess } from "node:child_process";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const COMOS = process.env.COMOS_BIN || "comos";

type Answer = { endpoint?: string; messages?: unknown[]; superseded?: boolean; text?: string };

function hook(event: "busy" | "idle", onChild?: (c: ChildProcess) => void): Promise<Answer> {
  return new Promise((resolve) => {
    const child = spawn(COMOS, ["hook", "--kind", "pi", event, "--json"], {
      stdio: ["ignore", "pipe", "ignore"],
    });
    onChild?.(child);
    let out = "";
    child.stdout?.on("data", (d) => (out += d));
    child.on("error", () => resolve({}));
    child.on("close", () => {
      try {
        resolve(JSON.parse(out));
      } catch {
        resolve({}); // no daemon, no session, or the watch was killed
      }
    });
  });
}

export default function (pi: ExtensionAPI) {
  let watch: ChildProcess | undefined;
  let open = false;

  function deliver(text: string) {
    pi.sendMessage({ customType: "comos", content: text, display: true }, { triggerTurn: true });
  }

  async function arm() {
    if (!open || watch) return;
    const answer = await hook("idle", (c) => (watch = c));
    watch = undefined;
    if (answer.text) {
      deliver(answer.text);
    } else if (open && !answer.superseded && answer.endpoint) {
      arm(); // the watch timed out with no mail: keep watching
    }
  }

  pi.on("session_start", async () => {
    open = true;
    arm();
  });

  pi.on("before_agent_start", async (event) => {
    // A run the watch started already carries its mail.
    if (event.messageType !== "user") return;
    const answer = await hook("busy");
    if (answer.text) {
      return { message: { customType: "comos", content: answer.text, display: true } };
    }
  });

  pi.on("agent_settled", async () => {
    arm();
  });

  pi.on("session_shutdown", async () => {
    open = false;
    watch?.kill();
    watch = undefined;
  });
}
