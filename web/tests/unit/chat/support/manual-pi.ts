import type { components } from "#lib/api/generated/openapi.js";

type PauseReason = components["schemas"]["PauseReason"];
type HoldView = components["schemas"]["HoldView"];

export const NOW = Date.parse("2026-10-28T12:00:00.000Z");
export const RESET = "2026-10-28T13:00:00.000Z";

export const legacyPi = {
  reason: "limit_reached", provider: "pi", window: "weekly",
} satisfies PauseReason;

export const paidGo = {
  reason: "limit_reached", provider: "opencode", account: "go-b",
  window: "weekly", model: "opencode-go/deepseek-v4.1-flash",
} satisfies PauseReason;

export const confirmedKimi = {
  reason: "limit_reached", provider: "opencode", account: "go-c",
  window: "weekly", resets_at: RESET,
} satisfies PauseReason;

export const quotaHold = {
  reason: "quota_exhausted", provider: "opencode", account: "go-c",
  window: "weekly", wake_at: RESET,
} satisfies HoldView;

export const conversationMarker = { index: 0, scope: "conversation" } as const;
export const reasonMarker = { index: 0, scope: "reason" } as const;
