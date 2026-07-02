// Familiar — progressive-enhancement SSE client for the composer + copy/stop controls.
//
// Intercepts the composer submit and streams the assistant reply over `POST .../stream`
// (text/event-stream), appending tokens live. It degrades to the native one-shot POST
// (`.../messages`) whenever streaming is unavailable OR the request fails BEFORE the server has
// committed anything (a guard 4xx). Once the server begins streaming it has already persisted both
// turns, so an interrupted stream — including a user-initiated Stop — reloads the canonical thread
// instead of resubmitting.
(function () {
  "use strict";

  // --- per-message copy (works regardless of fetch/stream support) ----------
  // Delegated so it also covers bubbles the server re-renders after a reload. Copies the rendered
  // message text (textContent), so nothing HTML-active is ever placed on the clipboard.
  document.addEventListener("click", function (ev) {
    var t = ev.target;
    var btn = t && t.closest ? t.closest(".msg__copy") : null;
    if (!btn) return;
    var msg = btn.closest(".msg");
    var body = msg ? msg.querySelector(".msg__body") : null;
    if (!body) return;
    copyText(body.textContent || "", btn);
  });

  function copyText(text, btn) {
    var done = function () { flash(btn, "Copied"); };
    var fail = function () { flash(btn, "Copy failed"); };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(done, function () {
        if (!legacyCopy(text)) fail(); else done();
      });
    } else if (legacyCopy(text)) {
      done();
    } else {
      fail();
    }
  }

  // Fallback clipboard write for browsers without the async Clipboard API.
  function legacyCopy(text) {
    try {
      var ta = document.createElement("textarea");
      ta.value = text;
      ta.setAttribute("readonly", "");
      ta.style.position = "absolute";
      ta.style.left = "-9999px";
      document.body.appendChild(ta);
      ta.select();
      var ok = document.execCommand("copy");
      document.body.removeChild(ta);
      return ok;
    } catch (e) {
      return false;
    }
  }

  function flash(btn, label) {
    var prev = btn.getAttribute("data-label") || "Copy";
    btn.textContent = label;
    window.setTimeout(function () { btn.textContent = prev; }, 1200);
  }

  // --- streaming composer enhancement --------------------------------------
  var form = document.querySelector(".composer");
  if (!form) return; // empty state has no composer — nothing to enhance.

  setupPromptInsert(form);

  // Feature gate: need fetch + a readable body + a text decoder. Otherwise leave the native POST.
  if (!(window.fetch && window.ReadableStream && window.TextDecoder && window.FormData)) return;

  var action = form.getAttribute("action") || "";
  var m = action.match(/\/api\/conversations\/([^/]+)\/messages$/);
  if (!m) return;
  var convId = m[1];
  var streamUrl = "/api/conversations/" + convId + "/stream";

  var sendBtn = form.querySelector(".composer__send") || form.querySelector("button[type=submit]");
  var stopBtn = form.querySelector(".composer__stop");

  var liveBody = null; // the assistant bubble's body node we append tokens into.
  var reloaded = false;
  var controller = null; // AbortController for the in-flight stream, so Stop can close the SSE.
  var stopped = false; // set when the user hits Stop, so an aborted fetch does NOT resubmit.

  // Stop closes the SSE connection; the server has already persisted whatever streamed so far, so we
  // just reload the canonical thread (never resubmit).
  if (stopBtn) {
    stopBtn.addEventListener("click", function () {
      stopped = true;
      if (controller) {
        try { controller.abort(); } catch (e) {}
      }
      reload();
    });
  }

  form.addEventListener("submit", function (ev) {
    var textarea = form.querySelector("textarea[name=content]");
    var content = textarea ? textarea.value : "";
    // Empty/whitespace: let the native POST run so the 400 is identical to the non-JS path.
    if (!content || !content.trim()) return;

    ev.preventDefault();

    var fd = new FormData(form);
    stopped = false;
    controller = window.AbortController ? new AbortController() : null;
    setStreaming(true);

    fetch(streamUrl, {
      method: "POST",
      body: fd,
      credentials: "same-origin",
      headers: { Accept: "text/event-stream" },
      signal: controller ? controller.signal : undefined
    })
      .then(function (resp) {
        if (!resp.ok || !resp.body) {
          // Guard failure (auth/CSRF/owner/rate/validation): nothing committed — native fallback.
          setStreaming(false);
          nativeSubmit();
          return;
        }
        appendLiveBubbles(content);
        return readStream(resp.body);
      })
      .catch(function () {
        // A user Stop aborts the fetch: the server kept what streamed — reload, do NOT resubmit.
        if (stopped) {
          reload();
          return;
        }
        setStreaming(false);
        nativeSubmit();
      });
  });

  // Toggle the composer between idle (Send) and streaming (Stop) affordances.
  function setStreaming(on) {
    if (sendBtn) sendBtn.disabled = on;
    if (stopBtn) stopBtn.hidden = !on;
  }

  // HTMLFormElement.submit() does NOT re-fire the submit event, so this never recurses.
  function nativeSubmit() {
    form.submit();
  }

  function setupPromptInsert(form) {
    var select = form.querySelector(".prompt-picker__select");
    var button = form.querySelector(".prompt-picker__insert");
    var bodies = form.querySelector(".prompt-picker__bodies");
    var textarea = form.querySelector("textarea[name=content]");
    if (!select || !button || !bodies || !textarea) return;

    button.addEventListener("click", function () {
      var text = promptText(select.value, bodies);
      if (!text) return;
      var current = textarea.value || "";
      textarea.value = current.trim()
        ? current.replace(/\s*$/, "") + "\n\n" + text
        : text;
      textarea.focus();
    });
  }

  function promptText(id, bodies) {
    var nodes = bodies.children || [];
    for (var i = 0; i < nodes.length; i++) {
      if (nodes[i].getAttribute("data-prompt-id") === id) {
        return nodes[i].textContent || "";
      }
    }
    return "";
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
      // Mid-stream break (incl. a user Stop): the server already persisted — reload, do NOT resubmit.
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
