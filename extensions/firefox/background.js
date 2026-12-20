const NATIVE_HOST = "io.oksyd.passkeys";
const PROTOCOL_VERSION = 1;
const EXTENSION_VERSION = browser.runtime.getManifest().version;
const MAX_REQUEST_BYTES = 512 * 1024;
const activeRequests = new Map();

browser.runtime.onMessage.addListener((message, sender) => {
  if (!isBridgeMessage(message) || !sender.tab || !sender.url) {
    return undefined;
  }

  const key = requestKey(sender, message.id);
  if (message.type === "cancel") {
    const active = activeRequests.get(key);
    if (active) {
      active.cancelled = true;
      active.port.disconnect();
    }
    return Promise.resolve({ cancelled: true });
  }

  if (message.type !== "request") {
    return undefined;
  }
  return forwardToNative(message, sender, key);
});

function forwardToNative(message, sender, key) {
  if (activeRequests.has(key)) {
    return Promise.resolve(errorResponse(
      message.id,
      "InvalidStateError",
      translate("frameRequestAlreadyActive"),
      false,
    ));
  }

  let frameUrl;
  let topUrl;
  try {
    frameUrl = new URL(sender.url);
    topUrl = new URL(sender.tab.url);
  } catch {
    return Promise.resolve(errorResponse(
      message.id,
      "SecurityError",
      translate("originUnavailable"),
      false,
    ));
  }

  if (!isAllowedOrigin(frameUrl)) {
    return Promise.resolve(errorResponse(
      message.id,
      "SecurityError",
      translate("httpsRequired"),
      false,
    ));
  }

  if (frameUrl.origin !== topUrl.origin) {
    return Promise.resolve(errorResponse(
      message.id,
      "NotAllowedError",
      translate("crossOriginUsesFirefox"),
      true,
    ));
  }

  const nativeRequest = {
    version: PROTOCOL_VERSION,
    clientVersion: EXTENSION_VERSION,
    id: message.id,
    operation: message.operation,
    origin: frameUrl.origin,
    options: message.options,
  };
  const encodedRequest = new TextEncoder().encode(JSON.stringify(nativeRequest));
  if (encodedRequest.byteLength > MAX_REQUEST_BYTES) {
    return Promise.resolve(errorResponse(
      message.id,
      "TypeError",
      translate("requestTooLarge"),
      false,
    ));
  }

  return new Promise((resolve) => {
    let settled = false;
    const port = browser.runtime.connectNative(NATIVE_HOST);
    const active = { port, cancelled: false };
    activeRequests.set(key, active);

    const finish = (response) => {
      if (settled) {
        return;
      }
      settled = true;
      activeRequests.delete(key);
      resolve(response);
    };

    port.onMessage.addListener((response) => {
      if (
        !response
        || response.version !== PROTOCOL_VERSION
        || response.id !== message.id
        || typeof response.ok !== "boolean"
      ) {
        finish(errorResponse(
          message.id,
          "UnknownError",
          translate("invalidNativeResponse"),
          false,
        ));
        return;
      }
      if (!versionsAreCompatible(EXTENSION_VERSION, response.hostVersion)) {
        finish(errorResponse(
          message.id,
          "NotSupportedError",
          translate("incompatibleNativeVersion"),
          false,
        ));
        port.disconnect();
        return;
      }
      finish(response);
      port.disconnect();
    });

    port.onDisconnect.addListener((disconnectedPort) => {
      if (active.cancelled) {
        finish(errorResponse(
          message.id,
          "AbortError",
          translate("operationAborted"),
          false,
        ));
        return;
      }
      const detail = disconnectedPort.error?.message;
      console.error("oksyd native host disconnected before responding.", detail || "");
      finish(errorResponse(
        message.id,
        "NotAllowedError",
        detail ? translate("nativeUnavailable") : translate("nativeConnectionClosed"),
        false,
      ));
    });

    try {
      port.postMessage(nativeRequest);
    } catch (error) {
      console.error("Could not send a request to the oksyd native host.", error);
      finish(errorResponse(
        message.id,
        "NotAllowedError",
        translate("nativeContactFailed"),
        false,
      ));
      port.disconnect();
    }
  });
}

function versionsAreCompatible(client, host) {
  const clientLine = compatibilityLine(client);
  const hostLine = compatibilityLine(host);
  if (!clientLine || !hostLine || clientLine.major !== hostLine.major) {
    return false;
  }
  return clientLine.major !== 0 || clientLine.minor === hostLine.minor;
}

function compatibilityLine(version) {
  if (typeof version !== "string") {
    return null;
  }
  const match = /^(?<major>\d+)\.(?<minor>\d+)(?:\.|$)/u.exec(version);
  return match
    ? { major: Number(match.groups.major), minor: Number(match.groups.minor) }
    : null;
}

function isBridgeMessage(message) {
  return Boolean(
    message
    && message.source === "oksyd-passkeys-content"
    && typeof message.type === "string"
    && typeof message.id === "string"
    && message.id.length > 0
    && message.id.length <= 128,
  );
}

function requestKey(sender, id) {
  return `${sender.tab.id}:${sender.frameId ?? 0}:${id}`;
}

function isAllowedOrigin(url) {
  return url.protocol === "https:"
    || (url.protocol === "http:" && url.hostname === "localhost");
}

function errorResponse(id, name, message, fallback) {
  return {
    version: PROTOCOL_VERSION,
    id,
    ok: false,
    error: { name, message, fallback },
  };
}

function translate(key) {
  return browser.i18n.getMessage(key) || key;
}
