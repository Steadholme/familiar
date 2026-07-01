// Familiar — progressive-enhancement SSE client for the composer.
//
// Intercepts the composer submit and streams the assistant reply over `POST .../stream`
// (text/event-stream), appending tokens live. It degrades to the native one-shot POST
// (`.../messages`) whenever streaming is unavailable OR the request fails BEFORE the server has
// committed anything (a guard 4xx). Once the server begins streaming it has already persisted both
// turns, so an interrupted stream reloads the canonical thread instead of resubmitting.
(function () {
  "use strict";

  var form = document.querySelector(".composer");
  if (!form) return; // empty state has no composer — nothing to enhance.

  // Feature gate: need fetch + a readable body + a text decoder. Otherwise leave the native POST.
  if (!(window.fetch && window.ReadableStream && window.TextDecoder && window.FormData)) return;

  var action = form.getAttribute("action") || "";
  var m = action.match(/\/api\/conversations\/([^/]+)\/messages$/);
  if (!m) return;
  var convId = m[1];
  var streamUrl = "/api/conversations/" + convId + "/stream";

  var liveBody = null; // the assistant bubble's body node we append tokens into.
  var reloaded = false;

  form.addEventListener("submit", function (ev) {
    var textarea = form.querySelector("textarea[name=content]");
    var content = textarea ? textarea.value : "";
    // Empty/whitespace: let the native POST run so the 400 is identical to the non-JS path.
    if (!content || !content.trim()) return;

    ev.preventDefault();

    var fd = new FormData(form);
    var btn = form.querySelector("button[type=submit]");
    if (btn) btn.disabled = true;

    fetch(streamUrl, {
      method: "POST",
      body: fd,
      credentials: "same-origin",
      headers: { Accept: "text/event-stream" }
    })
      .then(function (resp) {
        if (!resp.ok || !resp.body) {
          // Guard failure (auth/CSRF/owner/rate/validation): nothing committed — native fallback.
          nativeSubmit();
          return;
        }
        appendLiveBubbles(content);
        return readStream(resp.body);
      })
      .catch(function () {
        nativeSubmit();
      });
  });

  // HTMLFormElement.submit() does NOT re-fire the submit event, so this never recurses.
  function nativeSubmit() {
    form.submit();
  }

  function appendLiveBubbles(userText) {
    var messages = document.querySelector(".messages");
    if (!messages) return;
    var hint = messages.querySelector(".thread__hint");
    if (hint) hint.remove();
    messages.appendChild(bubble("user", "You", userText));
    var assistant = bubble("assistant", "Familiar", "");
    messages.appendChild(assistant);
    liveBody = assistant.querySelector(".msg__body");
    var textarea = form.querySelector("textarea[name=content]");
    if (textarea) textarea.value = "";
    assistant.scrollIntoView({ block: "end" });
  }

  // Build a bubble matching the server-rendered structure. Text is set via textContent, so any
  // remote/user text is inert — it can NEVER inject markup while streaming.
  function bubble(cls, label, text) {
    var wrap = document.createElement("div");
    wrap.className = "msg msg--" + cls;
    var meta = document.createElement("div");
    meta.className = "msg__meta";
    var role = document.createElement("span");
    role.className = "msg__role";
    role.textContent = label;
    meta.appendChild(role);
    var body = document.createElement("div");
    body.className = "msg__body markdown";
    body.textContent = text;
    wrap.appendChild(meta);
    wrap.appendChild(body);
    return wrap;
  }

  function readStream(stream) {
    var reader = stream.getReader();
    var decoder = new TextDecoder();
    var buffer = "";

    function pump() {
      return reader.read().then(function (res) {
        if (res.done) {
          reload();
          return;
        }
        buffer += decoder.decode(res.value, { stream: true });
        var idx;
        while ((idx = buffer.indexOf("\n\n")) >= 0) {
          handleFrame(buffer.slice(0, idx));
          buffer = buffer.slice(idx + 2);
        }
        return pump();
      });
    }

    return pump().catch(function () {
      // Mid-stream break: the server already persisted both turns — reload, do NOT resubmit.
      reload();
    });
  }

  function handleFrame(frame) {
    var data = null;
    frame.split("\n").forEach(function (line) {
      if (line.indexOf("data:") === 0) data = line.slice(5).trim();
    });
    if (!data) return;
    var obj;
    try {
      obj = JSON.parse(data);
    } catch (e) {
      return;
    }
    if (obj.done) {
      reload();
      return;
    }
    if (obj.t != null && liveBody) {
      liveBody.textContent += obj.t;
    }
  }

  // Reload the canonical, server-sanitized thread (markdown rendered, action cards, regenerate).
  function reload() {
    if (reloaded) return;
    reloaded = true;
    window.location.assign("/?c=" + encodeURIComponent(convId));
  }
})();
