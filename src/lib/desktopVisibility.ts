import type { Session } from "../types";

/// Claude 데스크톱 앱 세션인데 앱 화면(주 창·분할 창)에 없으면 카드를 숨긴다.
/// visible이 null이면 판단 불가 — 아무것도 숨기지 않는다.
/// 권한 요청을 기다리는 카드는 답할 수 있게 항상 보인다.
export function isHiddenDesktopCard(sess: Session, visible: ReadonlySet<string> | null): boolean {
  if (!sess.desktopApp || !visible) return false;
  if (sess.pendingPermissions.length > 0) return false;
  return !visible.has(sess.sessionId);
}
