const CHANNEL = "io.oksyd.passkeys.bridge.v1";
const pending = new Set();

setTimeout(() => {
  window.postMessage({
    channel: CHANNEL,
    direction: "extension-to-page",
    localization: {
      invalidCredential: translate("invalidCredential"),
      passkeyOperationFailed: translate("passkeyOperationFailed"),
      operationAborted: translate("operationAborted"),
      invalidWebAuthnOptions: translate("invalidWebAuthnOptions"),
    },
  }, "*");
}, 0);

window.addEventListener("message", (event) => {
  if (
    event.source !== window
    || !event.data
    || event.data.channel !== CHANNEL
    || event.data.direction !== "page-to-extension"
  ) {
    return;
  }

  const message = event.data.message;
  if (!isRequest(message)) {
    return;
  }

  if (message.type === "cancel") {
    browser.runtime.sendMessage({
      source: "oksyd-passkeys-content",
      type: "cancel",
      id: message.id,
    }).catch(() => {});
    return;
  }

  if (pending.has(message.id)) {
    postResponse({
      version: 1,
      id: message.id,
      ok: false,
      error: {
        name: "InvalidStateError",
        message: translate("requestAlreadyActive"),
        fallback: false,
      },
    });
    return;
  }

  pending.add(message.id);
  browser.runtime.sendMessage({
    source: "oksyd-passkeys-content",
    type: "request",
    id: message.id,
    operation: message.operation,
    options: message.options,
  }).then(postResponse).catch((error) => {
    console.error("Could not reach the oksyd extension background.", error);
    postResponse({
      version: 1,
      id: message.id,
      ok: false,
      error: {
        name: "NotAllowedError",
        message: translate("nativeContactFailed"),
        fallback: false,
      },
    });
  }).finally(() => {
    pending.delete(message.id);
  });
});

function postResponse(response) {
  window.postMessage({
    channel: CHANNEL,
    direction: "extension-to-page",
    response,
  }, "*");
}

function isRequest(message) {
  if (
    !message
    || typeof message.id !== "string"
    || message.id.length === 0
    || message.id.length > 128
  ) {
    return false;
  }
  if (message.type === "cancel") {
    return true;
  }
  return message.type === "request"
    && (message.operation === "create" || message.operation === "get")
    && message.options
    && message.options.publicKey !== null
    && typeof message.options.publicKey === "object"
    && !Array.isArray(message.options.publicKey);
}

function translate(key) {
  return browser.i18n.getMessage(key) || key;
}
