"use strict";
// WebAuthn speaks ArrayBuffers; the server speaks JSON with unpadded base64url.
const decode = (text) =>
  Uint8Array.from(atob(text.replace(/-/g, "+").replace(/_/g, "/")), (c) => c.charCodeAt(0));
const encode = (buffer) =>
  btoa(String.fromCharCode(...new Uint8Array(buffer)))
    .replace(/\+/g, "-")
    .replace(/\//g, "_")
    .replace(/=+$/, "");

async function post(url, body) {
  const response = await fetch(url, {
    method: "POST",
    credentials: "same-origin",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  const answer = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(answer.detail || answer.title || "Something went wrong.");
  return answer;
}

function report(error) {
  const status = document.getElementById("passkey-status");
  // Cancelling the browser's prompt is not worth a message.
  if (status && error.name !== "NotAllowedError" && error.name !== "AbortError") {
    status.textContent = error.message;
  }
}

async function signIn(button) {
  const { ceremony, options } = await post("/auth/passkey/options", {});
  const publicKey = options.publicKey;
  publicKey.challenge = decode(publicKey.challenge);
  for (const allowed of publicKey.allowCredentials || []) allowed.id = decode(allowed.id);
  const credential = await navigator.credentials.get({ publicKey });
  const response = credential.response;
  const { redirect } = await post("/auth/passkey", {
    ceremony,
    return_to: button.dataset.returnTo || null,
    credential: {
      id: credential.id,
      rawId: encode(credential.rawId),
      type: credential.type,
      response: {
        authenticatorData: encode(response.authenticatorData),
        clientDataJSON: encode(response.clientDataJSON),
        signature: encode(response.signature),
        userHandle: response.userHandle ? encode(response.userHandle) : null,
      },
      extensions: credential.getClientExtensionResults(),
    },
  });
  window.location.assign(redirect);
}

async function register(form) {
  const { ceremony, options } = await post("/account/passkeys/options", {});
  const publicKey = options.publicKey;
  publicKey.challenge = decode(publicKey.challenge);
  publicKey.user.id = decode(publicKey.user.id);
  for (const excluded of publicKey.excludeCredentials || []) excluded.id = decode(excluded.id);
  const credential = await navigator.credentials.create({ publicKey });
  const response = credential.response;
  await post("/account/passkeys", {
    ceremony,
    name: new FormData(form).get("name"),
    credential: {
      id: credential.id,
      rawId: encode(credential.rawId),
      type: credential.type,
      response: {
        attestationObject: encode(response.attestationObject),
        clientDataJSON: encode(response.clientDataJSON),
        transports: response.getTransports ? response.getTransports() : undefined,
      },
      extensions: credential.getClientExtensionResults(),
    },
  });
  window.location.reload();
}

if (window.PublicKeyCredential) {
  for (const element of document.querySelectorAll("[data-passkey]")) element.hidden = false;
  const button = document.getElementById("passkey-sign-in");
  if (button) button.addEventListener("click", () => signIn(button).catch(report));
  const form = document.getElementById("passkey-add");
  if (form) {
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      register(form).catch(report);
    });
  }
}
