import {
  saveExtensionLaunchConfig,
  type ChromeStorageArea,
} from "./chrome-adapter.ts";
import { requestLocalPairing } from "./local-pairing.ts";
import {
  activatePairing,
  readBrowserConnectionState,
  type BrowserConnectionState,
} from "./pair-activation.ts";
import {
  detachCurrentTab,
  shareCurrentTab,
  type PopupBrowserApi,
} from "./popup-actions.ts";

const pairLocalElement =
  document.querySelector<HTMLButtonElement>("#pair-local");
const formElement =
  document.querySelector<HTMLFormElement>("#pair-form");
const bridgeUrlElement =
  document.querySelector<HTMLInputElement>("#bridge-url");
const launchTokenElement =
  document.querySelector<HTMLInputElement>("#launch-token");
const statusElement =
  document.querySelector<HTMLElement>("#status");
const shareTtlElement =
  document.querySelector<HTMLSelectElement>("#share-ttl");
const shareNavigateElement =
  document.querySelector<HTMLInputElement>("#share-navigate");
const shareUploadElement =
  document.querySelector<HTMLInputElement>("#share-upload");
const shareCurrentElement =
  document.querySelector<HTMLButtonElement>("#share-current");
const detachCurrentElement =
  document.querySelector<HTMLButtonElement>("#detach-current");
const shareStatusElement =
  document.querySelector<HTMLElement>("#share-status");

if (
  !pairLocalElement ||
  !formElement ||
  !bridgeUrlElement ||
  !launchTokenElement ||
  !statusElement ||
  !shareTtlElement ||
  !shareNavigateElement ||
  !shareUploadElement ||
  !shareCurrentElement ||
  !detachCurrentElement ||
  !shareStatusElement
) {
  throw new Error("Tetherplane browser popup is incomplete");
}

const pairLocalButton = pairLocalElement;
const form = formElement;
const bridgeUrl = bridgeUrlElement;
const launchToken = launchTokenElement;
const status = statusElement;
const shareTtl = shareTtlElement;
const shareNavigate = shareNavigateElement;
const shareUpload = shareUploadElement;
const shareCurrent = shareCurrentElement;
const detachCurrent = detachCurrentElement;
const shareStatus = shareStatusElement;

const sessionStorage =
  chrome.storage.session as unknown as ChromeStorageArea;

const popupApi: PopupBrowserApi = {
  activeTabs: () =>
    chrome.tabs.query({
      active: true,
      currentWindow: true,
    }),

  sendMessage: (message) =>
    chrome.runtime.sendMessage(message),
};

pairLocalButton.addEventListener("click", () => {
  void pairLocally();
});

form.addEventListener("submit", (event) => {
  event.preventDefault();
  void pairManually();
});

shareCurrent.addEventListener("click", () => {
  void share();
});

detachCurrent.addEventListener("click", () => {
  void detach();
});

async function activate(
  config: {
    bridge_url: string;
    launch_token: string;
  },
): Promise<void> {
  await activatePairing(
    config,
    {
      save: (value) =>
        saveExtensionLaunchConfig(
          sessionStorage,
          value,
        ),

      sendMessage: (message) =>
        chrome.runtime.sendMessage(message),
    },
  );
}

let pairingBusy = false;
let statusCheckBusy = false;
let pairingNotice = "";

function readConnectionStatus(): Promise<BrowserConnectionState> {
  return readBrowserConnectionState((message) =>
    chrome.runtime.sendMessage(message),
  );
}

function displayConnectionState(state: BrowserConnectionState): void {
  if (state === "connected") {
    pairingNotice = "";
    status.textContent = "Connected to local Tetherplane.";
    pairLocalButton.textContent = "Already connected";
    pairLocalButton.disabled = true;
  } else {
    pairLocalButton.textContent =
      state === "reconnecting" ? "Retry local pairing" : "Pair with local Tetherplane";
    pairLocalButton.disabled = pairingBusy;
    status.textContent =
      pairingNotice ||
      (state === "reconnecting"
        ? "Paired. Reconnecting..."
        : state === "unpaired"
          ? "Not paired."
          : "Connection status unavailable.");
  }
}

async function refreshConnectionStatus(): Promise<void> {
  if (pairingBusy || statusCheckBusy) return;
  statusCheckBusy = true;
  try {
    const state = await readConnectionStatus();
    if (!pairingBusy) displayConnectionState(state);
  } finally {
    statusCheckBusy = false;
  }
}

async function pairLocally(): Promise<void> {
  if (pairingBusy) return;
  pairingBusy = true;
  pairingNotice = "";
  pairLocalButton.disabled = true;
  try {
    const before = await readConnectionStatus();
    if (before === "connected") return;
    if (before === "unknown") {
      pairingNotice = "Cannot confirm current connection. Reopen the popup and retry.";
      return;
    }
    status.textContent = "Requesting local pairing...";
    const config = await requestLocalPairing(fetch, chrome.runtime.id);
    await activate(config);
  } catch {
    pairingNotice = "Local pairing unavailable. Check the bridge and retry.";
  } finally {
    pairingBusy = false;
    displayConnectionState(await readConnectionStatus());
  }
}

async function pairManually(): Promise<void> {
  if (pairingBusy) return;
  pairingBusy = true;
  pairingNotice = "";
  pairLocalButton.disabled = true;
  try {
    const before = await readConnectionStatus();
    if (before === "connected") return;
    if (before === "unknown") {
      pairingNotice = "Cannot confirm current connection. Reopen the popup and retry.";
      return;
    }
    await activate({
      bridge_url: bridgeUrl.value,
      launch_token: launchToken.value,
    });
  } catch {
    pairingNotice = "Manual pairing failed. Check the local configuration.";
  } finally {
    launchToken.value = "";
    pairingBusy = false;
    displayConnectionState(await readConnectionStatus());
  }
}

void refreshConnectionStatus();
setInterval(() => void refreshConnectionStatus(), 1500);

async function share(): Promise<void> {
  shareStatus.textContent = "";

  try {
    const ttlMs = Number(shareTtl.value);

    const response =
      await shareCurrentTab(
        popupApi,
        {
          ttl_ms: ttlMs,
          allow_navigate:
            shareNavigate.checked,
          allow_upload:
            shareUpload.checked,
        },
      );

    assertApprovalResponse(response);

    shareStatus.textContent =
      "Current tab shared. Grant expires automatically.";
  } catch (error) {
    shareStatus.textContent =
      error instanceof Error
        ? error.message
        : "Share failed";
  }
}

async function detach(): Promise<void> {
  shareStatus.textContent = "";

  try {
    const response =
      await detachCurrentTab(popupApi);

    assertApprovalResponse(response);

    shareStatus.textContent =
      "Current tab is no longer shared.";
  } catch (error) {
    shareStatus.textContent =
      error instanceof Error
        ? error.message
        : "Detach failed";
  }
}

function assertApprovalResponse(
  response: unknown,
): void {
  if (
    typeof response !== "object" ||
    response === null ||
    !("ok" in response) ||
    (response as { ok?: unknown }).ok !== true
  ) {
    const message =
      typeof response === "object" &&
      response !== null &&
      "error" in response &&
      typeof (
        response as { error?: unknown }
      ).error === "string"
        ? (response as { error: string }).error
        : "Local approval request failed";

    throw new Error(message);
  }
}