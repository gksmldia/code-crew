import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

const POLL_MS = 2 * 1000;

function sameIds(a: ReadonlySet<string> | null, b: ReadonlySet<string> | null): boolean {
  if (a === b) return true;
  if (!a || !b || a.size !== b.size) return false;
  for (const id of a) if (!b.has(id)) return false;
  return true;
}

/// Claude 데스크톱 앱 화면에 떠 있는 세션 ID 집합. 읽지 못하면 null.
export function useDesktopVisibleSessions(): ReadonlySet<string> | null {
  const [visible, setVisible] = useState<ReadonlySet<string> | null>(null);
  useEffect(() => {
    let alive = true;
    const poll = () => {
      void invoke<string[] | null>("desktop_visible_sessions")
        .then((ids) => (ids ? new Set(ids) : null))
        .catch(() => null)
        .then((next) => {
          // 값이 같으면 상태를 바꾸지 않아 불필요한 리렌더를 막는다.
          if (alive) setVisible((prev) => (sameIds(prev, next) ? prev : next));
        });
    };
    poll();
    const t = setInterval(poll, POLL_MS);
    return () => {
      alive = false;
      clearInterval(t);
    };
  }, []);
  return visible;
}
