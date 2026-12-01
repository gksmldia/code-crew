import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";
import { PhysicalSize } from "@tauri-apps/api/dpi";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { check } from "@tauri-apps/plugin-updater";
import { useStore } from "./store";
import { PetCard } from "./components/PetCard";
import { useIdleSweep } from "./hooks/useIdleSweep";
import { useDesktopVisibleSessions } from "./hooks/useDesktopVisibleSessions";
import { isHiddenDesktopCard } from "./lib/desktopVisibility";
import { rowContentWidth } from "./lib/windowSize";
import type { Event, Message } from "./types";
import "./App.css";

interface ProjectFile {
  project_key: string;
  display_name: string;
  messages: Array<{
    id: string;
    agent_name: string;
    pet: Message["pet"];
    tool_emoji?: string;
    tool_name?: string;
    text: string;
    kind: Message["kind"];
    timestamp: number;
  }>;
}

type PendingUpdate = NonNullable<Awaited<ReturnType<typeof check>>>;
type UpdateState =
  | { kind: "idle" }
  | { kind: "checking" }
  | { kind: "available"; version: string }
  | { kind: "installing" }
  | { kind: "current" }
  | { kind: "error" };

async function deriveProjectKey(cwd: string): Promise<string> {
  try {
    return await invoke<string>("derive_project_key", { cwd });
  } catch {
    return cwd;
  }
}

async function deriveDisplayName(cwd: string): Promise<string | null> {
  try {
    return await invoke<string>("derive_display_name", { cwd });
  } catch {
    return null;
  }
}

function App() {
  useIdleSweep();
  const desktopVisible = useDesktopVisibleSessions();
  const sessions = useStore((s) => s.sessions);
  const sessionOrder = useStore((s) => s.sessionOrder);
  const applyEvent = useStore((s) => s.applyEvent);
  const addRestored = useStore((s) => s.addRestoredMessages);
  const restoredRef = useRef<Set<string>>(new Set());
  const pendingUpdateRef = useRef<PendingUpdate | null>(null);
  const scrollerRef = useRef<HTMLDivElement>(null);
  const headerRef = useRef<HTMLElement>(null);
  const [updateState, setUpdateState] = useState<UpdateState>({ kind: "idle" });
  const checkForUpdates = async (manual = false) => {
    if (updateState.kind === "checking" || updateState.kind === "installing") return;
    if (manual) setUpdateState({ kind: "checking" });
    try {
      const update = await check();
      pendingUpdateRef.current = update;
      if (update) {
        setUpdateState({ kind: "available", version: update.version });
      } else if (manual) {
        setUpdateState({ kind: "current" });
        window.setTimeout(() => {
          setUpdateState((state) => state.kind === "current" ? { kind: "idle" } : state);
        }, 2500);
      }
    } catch {
      pendingUpdateRef.current = null;
      if (manual) {
        setUpdateState({ kind: "error" });
        window.setTimeout(() => {
          setUpdateState((state) => state.kind === "error" ? { kind: "idle" } : state);
        }, 3000);
      }
    }
  };

  const installUpdate = async () => {
    const update = pendingUpdateRef.current;
    if (!update || updateState.kind === "installing") return;
    setUpdateState({ kind: "installing" });
    try {
      await update.downloadAndInstall();
      // Tauri의 relaunch() 대신 자체 커맨드. LaunchAgent 프로세스 그룹 문제 회피(lib.rs `restart_app`).
      await invoke("restart_app");
    } catch {
      setUpdateState({ kind: "available", version: update.version });
    }
  };

  useEffect(() => {
    void checkForUpdates(false);
    // Run once at startup; user-triggered checks use the header control.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    const el = scrollerRef.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      if (e.deltaY === 0) return;
      if (e.deltaX !== 0) return;
      // If the cursor sits inside a child that can scroll vertically, leave the
      // event alone — converting deltaY into scrollLeft would otherwise
      // cannibalize the inner message lists' wheel scroll.
      let node = e.target as HTMLElement | null;
      while (node && node !== el) {
        const style = window.getComputedStyle(node);
        const overflowY = style.overflowY;
        if (
          (overflowY === "auto" || overflowY === "scroll") &&
          node.scrollHeight > node.clientHeight
        ) {
          return;
        }
        node = node.parentElement;
      }
      // No inner vertical scroll consumer — translate vertical wheel into
      // horizontal pan over the card row. Half-speed so a single flick doesn't
      // overshoot; native horizontal wheel (deltaX) is left alone.
      e.preventDefault();
      el.scrollLeft += e.deltaY * 0.5;
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, []);

  useEffect(() => {
    const un = listen<Event>("event", async (e) => {
      const ev = e.payload;
      applyEvent(ev);
      // SessionStart는 위젯이 그 세션보다 먼저 떠 있을 때만 도착한다. 세션 도중
      // 위젯을 켜면 다른 이벤트가 카드를 먼저 만들고, 이름이 그 순간 cwd의 마지막
      // 폴더(예: src-tauri)로 굳고 projectKey가 비어 이력도 안 쌓인다. cwd가 실린
      // 이벤트면 종류와 무관하게 세션당 한 번 보정한다.
      const cwd = "cwd" in ev ? ev.cwd : undefined;
      const sid = "session_id" in ev ? ev.session_id : undefined;
      if (cwd && sid && !restoredRef.current.has(sid)) {
        restoredRef.current.add(sid);
        const [projectKey, displayName] = await Promise.all([
          deriveProjectKey(cwd),
          deriveDisplayName(cwd),
        ]);
        useStore.getState().setProjectKey(sid, projectKey);
        if (displayName) useStore.getState().setDisplayName(sid, displayName);
        const file = await invoke<ProjectFile | null>("load_project_history", { projectKey });
        if (file) {
          const msgs: Message[] = file.messages.map((m) => ({
            id: m.id,
            agentName: m.agent_name,
            pet: m.pet,
            toolEmoji: m.tool_emoji,
            toolName: m.tool_name,
            text: m.text,
            kind: m.kind,
            timestamp: m.timestamp,
          }));
          addRestored(sid, msgs);
        }
      }
    });
    return () => {
      un.then((u) => u());
    };
  }, [applyEvent, addRestored]);

  const list = sessionOrder
    .map((id) => sessions[id])
    .filter((s): s is NonNullable<typeof s> => Boolean(s))
    // Claude 앱에서 다른 세션으로 넘어간 카드는 숨긴다(세션 정리 규칙과 별개).
    .filter((s) => !isHiddenDesktopCard(s, desktopVisible));

  const startDrag = (e: React.MouseEvent) => {
    const target = e.target as HTMLElement;
    if (target.closest("button")) return;
    if (target.closest("[data-card]")) return;
    void getCurrentWindow().startDragging();
  };

  // 한 줄 flex 컨테이너가 넘치지 않는 최소 폭을 실측한다.
  const measureRowWidth = (container: HTMLElement, widths: number[]) => {
    const style = window.getComputedStyle(container);
    return rowContentWidth(
      widths,
      Number.parseFloat(style.columnGap) || 0,
      Number.parseFloat(style.paddingLeft) || 0,
      Number.parseFloat(style.paddingRight) || 0,
    );
  };

  const fitWindowWidthToCards = async () => {
    const scroller = scrollerRef.current;
    if (!scroller) return;

    const cards = Array.from(scroller.querySelectorAll<HTMLElement>("[data-card]"));
    // 헤더는 여백(flex-1)이 늘어나므로 여백을 0으로 보고 실제 콘텐츠 폭만 더한다.
    const header = headerRef.current;
    const headerWidth = header
      ? measureRowWidth(
          header,
          Array.from(header.children).map((child) =>
            child.hasAttribute("data-spacer") ? 0 : child.getBoundingClientRect().width,
          ),
        )
      : 0;
    const cardsWidth = measureRowWidth(
      scroller,
      cards.map((card) => card.getBoundingClientRect().width),
    );
    // 카드가 하나뿐이어도 헤더가 잘리는 폭까지는 줄이지 않는다.
    const width = Math.max(headerWidth, cardsWidth);

    try {
      const appWindow = getCurrentWindow();
      const [currentSize, scaleFactor] = await Promise.all([
        appWindow.innerSize(),
        appWindow.scaleFactor(),
      ]);
      await appWindow.setSize(
        new PhysicalSize(Math.round(width * scaleFactor), currentSize.height),
      );
    } catch (error) {
      console.error("Window width fit failed", error);
    }
  };

  const handleHeaderMouseDown = (e: React.MouseEvent) => {
    const target = e.target as HTMLElement;
    if (target.closest("button")) return;
    if (e.detail === 2) {
      void fitWindowWidthToCards();
      return;
    }
    startDrag(e);
  };

  return (
    <div className="h-full flex flex-col bg-white/65 dark:bg-gray-900/65 backdrop-blur relative">
      <header
        ref={headerRef}
        className="h-10 px-3 flex items-center gap-2 text-xs border-b border-black/10 dark:border-white/10 select-none"
        onMouseDown={handleHeaderMouseDown}
      >
        <span>🐾</span>
        <span className="font-semibold">code-crew</span>
        <span className="opacity-60">{list.length} sessions</span>
        <span data-spacer className="flex-1" />
        {updateState.kind === "available" ? (
          <button
            onClick={installUpdate}
            className="px-2 py-0.5 rounded bg-emerald-500/20 hover:bg-emerald-500/30"
            title={`Install ${updateState.version}`}
          >
            update {updateState.version}
          </button>
        ) : (
          <button
            onClick={() => void checkForUpdates(true)}
            disabled={updateState.kind === "checking" || updateState.kind === "installing"}
            className="px-2 py-0.5 rounded hover:bg-black/10 dark:hover:bg-white/10 disabled:opacity-50"
            title="Check for updates"
          >
            {updateState.kind === "checking"
              ? "checking"
              : updateState.kind === "installing"
                ? "installing"
                : updateState.kind === "current"
                  ? "current"
                  : updateState.kind === "error"
                    ? "failed"
                    : "update"}
          </button>
        )}
        <button
          onClick={() => getCurrentWindow().hide()}
          className="px-2 py-0.5 rounded hover:bg-black/10 dark:hover:bg-white/10"
          title="Hide"
        >
          —
        </button>
        <button
          onClick={() => getCurrentWindow().hide()}
          className="px-2 py-0.5 rounded hover:bg-red-500/30"
          title="Close"
        >
          ×
        </button>
      </header>
      <div ref={scrollerRef} className="flex-1 overflow-x-auto overflow-y-hidden flex gap-3 p-3" onMouseDown={startDrag}>
        {list.length === 0 ? (
          <div className="flex items-center justify-center flex-1 text-sm opacity-50">
            세션이 시작되면 여기에 펫이 나타나요
          </div>
        ) : (
          list.map((s) => <PetCard key={s.sessionId} session={s} />)
        )}
      </div>
    </div>
  );
}

export default App;
