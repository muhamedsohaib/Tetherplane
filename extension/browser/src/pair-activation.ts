import type {
  ExtensionLaunchConfig,
} from "./chrome-adapter.ts";

export const BROWSER_CONNECT_MESSAGE_TYPE =
  "tetherplane.browser.connect";

export type PairActivationDependencies = {
  save(config: ExtensionLaunchConfig): Promise<void>;
  sendMessage(
    message: Record<string, unknown>,
  ): Promise<unknown>;
};

export async function activatePairing(
  config: ExtensionLaunchConfig,
  dependencies: PairActivationDependencies,
): Promise<void> {
  await dependencies.save(config);

  const response = await dependencies.sendMessage({
    type: BROWSER_CONNECT_MESSAGE_TYPE,
  });

  if (
    typeof response !== "object" ||
    response === null ||
    Array.isArray(response) ||
    !("ok" in response) ||
    (response as { ok?: unknown }).ok !== true
  ) {
    const message =
      typeof response === "object" &&
      response !== null &&
      !Array.isArray(response) &&
      "error" in response &&
      typeof (response as { error?: unknown }).error === "string"
        ? (response as { error: string }).error
        : "Authenticated browser connection could not start";

    throw new Error(message);
  }
}

export function isBrowserConnectMessage(
  value: unknown,
): boolean {
  return (
    typeof value === "object" &&
    value !== null &&
    !Array.isArray(value) &&
    "type" in value &&
    (value as { type?: unknown }).type ===
      BROWSER_CONNECT_MESSAGE_TYPE
  );
}
export const BROWSER_CONNECTION_STATUS_MESSAGE_TYPE =
  "tetherplane.browser.connection_status";

export type BrowserConnectionState =
  | "connected"
  | "reconnecting"
  | "unpaired"
  | "unknown";

export function isBrowserConnectionStatusMessage(value: unknown): boolean {
  return (
    typeof value === "object" &&
    value !== null &&
    !Array.isArray(value) &&
    "type" in value &&
    value.type === BROWSER_CONNECTION_STATUS_MESSAGE_TYPE
  );
}

export async function readBrowserConnectionState(
  sendMessage: (message: Record<string, unknown>) => Promise<unknown>,
): Promise<BrowserConnectionState> {
  try {
    const reply = await sendMessage({ type: BROWSER_CONNECTION_STATUS_MESSAGE_TYPE });
    if (
      typeof reply === "object" &&
      reply !== null &&
      !Array.isArray(reply) &&
      "ok" in reply &&
      reply.ok === true &&
      "state" in reply &&
      (reply.state === "connected" ||
        reply.state === "reconnecting" ||
        reply.state === "unpaired")
    ) {
      return reply.state;
    }
  } catch {
    // Do not attempt a fresh pairing when the current state is unknown.
  }
  return "unknown";
}
