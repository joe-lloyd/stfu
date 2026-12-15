import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

interface CallPrompt { kind: "start" | "end"; app: string }

const COPY = {
  start: { title: (app: string) => `Call in ${app}`, yes: "Transcribe", no: "Not now", action: "start" },
  end: { title: () => "Call ended", yes: "Stop transcript", no: "Keep going", action: "stop" },
} as const;

const title = document.getElementById("title");
const yes = document.getElementById("yes");
const no = document.getElementById("no");
let action = "close";

void listen<CallPrompt>("call-prompt", ({ payload }) => {
  const copy = COPY[payload.kind];
  if (title) title.textContent = copy.title(payload.app);
  if (yes) yes.textContent = copy.yes;
  if (no) no.textContent = copy.no;
  action = copy.action;
});

yes?.addEventListener("click", () => void invoke("call_answer", { action }));
no?.addEventListener("click", () => void invoke("call_answer", { action: "close" }));
