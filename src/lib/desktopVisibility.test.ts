import { describe, expect, it } from "vitest";
import type { Session } from "../types";
import { isHiddenDesktopCard } from "./desktopVisibility";

// 판정에 쓰는 필드만 채운 최소 세션
function sess(over: Partial<Session>): Session {
  return { sessionId: "s1", desktopApp: true, pendingPermissions: [], ...over } as Session;
}

describe("isHiddenDesktopCard", () => {
  const visible = new Set(["shown"]);

  it("앱 화면에 없는 앱 세션은 숨긴다", () => {
    expect(isHiddenDesktopCard(sess({ sessionId: "other" }), visible)).toBe(true);
  });

  it("앱 화면에 있는 앱 세션은 보인다", () => {
    expect(isHiddenDesktopCard(sess({ sessionId: "shown" }), visible)).toBe(false);
  });

  it("터미널·IDE 세션(desktopApp 없음)은 항상 보인다", () => {
    expect(isHiddenDesktopCard(sess({ sessionId: "other", desktopApp: undefined }), visible)).toBe(false);
  });

  it("화면 정보를 못 읽으면(null) 숨기지 않는다", () => {
    expect(isHiddenDesktopCard(sess({ sessionId: "other" }), null)).toBe(false);
  });

  it("권한 요청 대기 중이면 화면에 없어도 보인다", () => {
    const pending = [{}] as Session["pendingPermissions"];
    expect(isHiddenDesktopCard(sess({ sessionId: "other", pendingPermissions: pending }), visible)).toBe(false);
  });
});
