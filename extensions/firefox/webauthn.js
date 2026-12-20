(() => {
  "use strict";

  const CHANNEL = "io.oksyd.passkeys.bridge.v1";
  const credentials = globalThis.navigator?.credentials;
  const prototype = globalThis.CredentialsContainer?.prototype;
  if (!credentials || !prototype || prototype.__oksydPasskeysInstalled) {
    return;
  }

  const originalCreate = prototype.create;
  const originalGet = prototype.get;
  const pending = new Map();
  const localized = {
    invalidCredential: "oksyd returned an invalid credential.",
    passkeyOperationFailed: "The passkey operation failed.",
    operationAborted: "The operation was aborted.",
    invalidWebAuthnOptions: "The WebAuthn options are invalid.",
  };

  Object.defineProperty(prototype, "__oksydPasskeysInstalled", {
    value: true,
    enumerable: false,
    configurable: false,
    writable: false,
  });

  Object.defineProperty(prototype, "create", {
    ...methodDescriptor(prototype, "create"),
    value: function create(options) {
      if (!options?.publicKey) {
        return Reflect.apply(originalCreate, this, [options]);
      }
      return requestOksyd("create", options, () => Reflect.apply(originalCreate, this, [options]));
    },
  });

  Object.defineProperty(prototype, "get", {
    ...methodDescriptor(prototype, "get"),
    value: function get(options) {
      if (!options?.publicKey || options.mediation === "conditional") {
        return Reflect.apply(originalGet, this, [options]);
      }
      return requestOksyd("get", options, () => Reflect.apply(originalGet, this, [options]));
    },
  });

  window.addEventListener("message", (event) => {
    if (
      event.source !== window
      || !event.data
      || event.data.channel !== CHANNEL
      || event.data.direction !== "extension-to-page"
    ) {
      return;
    }
    if (event.data.localization) {
      for (const key of Object.keys(localized)) {
        const value = event.data.localization[key];
        if (typeof value === "string" && value.length > 0 && value.length <= 256) {
          localized[key] = value;
        }
      }
      return;
    }
    const response = event.data.response;
    if (!response || response.version !== 1 || typeof response.id !== "string") {
      return;
    }
    const request = pending.get(response.id);
    if (!request) {
      return;
    }
    pending.delete(response.id);
    request.detachAbort();

    if (response.ok) {
      try {
        request.resolve(toPublicKeyCredential(response.credential, request.operation));
      } catch (error) {
        console.error("oksyd returned an invalid credential.", error);
        request.reject(new DOMException(
          localized.invalidCredential,
          "UnknownError",
        ));
      }
      return;
    }
    if (response.error?.fallback) {
      Promise.resolve().then(request.fallback).then(request.resolve, request.reject);
      return;
    }
    const message = response.error?.message || localized.passkeyOperationFailed;
    if (response.error?.name === "TypeError") {
      request.reject(new TypeError(message));
    } else {
      request.reject(new DOMException(
        message,
        validDomExceptionName(response.error?.name),
      ));
    }
  });

  function requestOksyd(operation, options, fallback) {
    if (options.signal?.aborted) {
      return Promise.reject(options.signal.reason || new DOMException(
        localized.operationAborted,
        "AbortError",
      ));
    }

    let normalized;
    try {
      normalized = normalizeOptions(options);
    } catch (error) {
      console.error("Could not normalize WebAuthn options.", error);
      return Promise.reject(new TypeError(localized.invalidWebAuthnOptions));
    }

    const id = requestId();
    return new Promise((resolve, reject) => {
      const onAbort = () => {
        if (!pending.delete(id)) {
          return;
        }
        postToExtension({ type: "cancel", id });
        reject(options.signal.reason || new DOMException(
          localized.operationAborted,
          "AbortError",
        ));
      };
      const detachAbort = () => options.signal?.removeEventListener("abort", onAbort);
      pending.set(id, { operation, fallback, resolve, reject, detachAbort });
      options.signal?.addEventListener("abort", onAbort, { once: true });
      postToExtension({
        type: "request",
        id,
        operation,
        options: normalized,
      });
    });
  }

  function postToExtension(message) {
    window.postMessage({
      channel: CHANNEL,
      direction: "page-to-extension",
      message,
    }, "*");
  }

  function normalizeOptions(options) {
    return {
      publicKey: normalizeValue(options.publicKey, new WeakSet(), 0),
    };
  }

  function normalizeValue(value, seen, depth) {
    if (depth > 20) {
      throw new TypeError("WebAuthn options are too deeply nested");
    }
    if (value instanceof ArrayBuffer) {
      return encodeBase64Url(new Uint8Array(value));
    }
    if (ArrayBuffer.isView(value)) {
      return encodeBase64Url(new Uint8Array(value.buffer, value.byteOffset, value.byteLength));
    }
    if (Array.isArray(value)) {
      return value.map((item) => normalizeValue(item, seen, depth + 1));
    }
    if (value && typeof value === "object") {
      if (seen.has(value)) {
        throw new TypeError("WebAuthn options contain a cycle");
      }
      seen.add(value);
      const result = {};
      for (const key of Object.keys(value)) {
        result[key] = normalizeValue(value[key], seen, depth + 1);
      }
      seen.delete(value);
      return result;
    }
    return value;
  }

  function toPublicKeyCredential(json, operation) {
    if (
      !json
      || typeof json.id !== "string"
      || typeof json.rawId !== "string"
      || !json.response
    ) {
      throw new TypeError("missing credential fields");
    }
    const response = operation === "create"
      ? attestationResponse(json.response)
      : assertionResponse(json.response);
    const extensionResults = json.clientExtensionResults || {};
    const credential = Object.create(globalThis.PublicKeyCredential?.prototype || Object.prototype);
    defineReadonly(credential, {
      id: json.id,
      rawId: decodeBase64Url(json.rawId),
      type: json.type || "public-key",
      response,
      authenticatorAttachment: json.authenticatorAttachment || "platform",
    });
    Object.defineProperties(credential, {
      getClientExtensionResults: {
        value: () => structuredCloneSafe(extensionResults),
        enumerable: false,
      },
      toJSON: {
        value: () => structuredCloneSafe(json),
        enumerable: false,
      },
    });
    return credential;
  }

  function attestationResponse(json) {
    const response = Object.create(
      globalThis.AuthenticatorAttestationResponse?.prototype || Object.prototype,
    );
    defineReadonly(response, {
      clientDataJSON: decodeBase64Url(json.clientDataJSON),
      attestationObject: decodeBase64Url(json.attestationObject),
    });
    Object.defineProperties(response, {
      getAuthenticatorData: {
        value: () => decodeBase64Url(json.authenticatorData),
      },
      getPublicKey: {
        value: () => json.publicKey ? decodeBase64Url(json.publicKey) : null,
      },
      getPublicKeyAlgorithm: {
        value: () => json.publicKeyAlgorithm,
      },
      getTransports: {
        value: () => Array.isArray(json.transports) ? [...json.transports] : ["internal"],
      },
    });
    return response;
  }

  function assertionResponse(json) {
    const response = Object.create(
      globalThis.AuthenticatorAssertionResponse?.prototype || Object.prototype,
    );
    defineReadonly(response, {
      clientDataJSON: decodeBase64Url(json.clientDataJSON),
      authenticatorData: decodeBase64Url(json.authenticatorData),
      signature: decodeBase64Url(json.signature),
      userHandle: json.userHandle ? decodeBase64Url(json.userHandle) : null,
    });
    return response;
  }

  function defineReadonly(target, properties) {
    for (const [name, value] of Object.entries(properties)) {
      Object.defineProperty(target, name, {
        value,
        enumerable: true,
        configurable: false,
        writable: false,
      });
    }
  }

  function methodDescriptor(target, name) {
    const descriptor = Object.getOwnPropertyDescriptor(target, name);
    return {
      configurable: descriptor?.configurable ?? true,
      enumerable: descriptor?.enumerable ?? false,
      writable: descriptor?.writable ?? true,
    };
  }

  function requestId() {
    const bytes = new Uint8Array(16);
    globalThis.crypto.getRandomValues(bytes);
    return encodeBase64Url(bytes);
  }

  function encodeBase64Url(bytes) {
    let binary = "";
    for (const byte of bytes) {
      binary += String.fromCharCode(byte);
    }
    return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/u, "");
  }

  function decodeBase64Url(value) {
    const normalized = value.replaceAll("-", "+").replaceAll("_", "/");
    const padded = normalized + "=".repeat((4 - normalized.length % 4) % 4);
    const binary = atob(padded);
    return Uint8Array.from(binary, (character) => character.charCodeAt(0)).buffer;
  }

  function structuredCloneSafe(value) {
    return globalThis.structuredClone
      ? globalThis.structuredClone(value)
      : JSON.parse(JSON.stringify(value));
  }

  function validDomExceptionName(name) {
    const supported = new Set([
      "AbortError",
      "ConstraintError",
      "InvalidStateError",
      "NotAllowedError",
      "NotSupportedError",
      "SecurityError",
      "UnknownError",
    ]);
    return supported.has(name) ? name : "UnknownError";
  }
})();
