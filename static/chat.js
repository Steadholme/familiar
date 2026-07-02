// Familiar — progressive-enhancement client for the chat surface.
//
// Everything here is ADDITIVE: with JS off, every control still works via its plain <form> POST
// (post/redirect/get). With JS on we upgrade the high-frequency writes (pin / rename / delete) to
// fetch() + optimistic DOM updates against the JSON twin endpoints, stream the assistant reply over
// SSE, and layer on search / counters / toasts. The SSE wire contract is unchanged: the composer
// POSTs `.../stream`, receives `data: {"t":"…"}` token events terminated by
// `data: {"done":true,"c":"…"}`, and the server-rendered DOM classes (.msg, .msg__body, etc.) are
// preserved so a reload shows the canonical, sanitized thread.
(function () {
  "use strict";

  // The pinned-conversation glyph — a STATIC, trusted constant byte-identical to the server's
  // PIN_SVG. It carries no remote/user data, so injecting it as markup is safe; every remote or
  // user-supplied string elsewhere is set via textContent only.
  var PIN_SVG = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/></svg>';

  // --- shared helpers --------------------------------------------------------

  // The page carries one double-submit CSRF token; every form embeds it, so the first field is it.
  function csrfToken() {
    var f = document.querySelector("input[name=csrf_token]");
    return f ? f.value : "";
  }

  function encodeForm(obj) {
    var parts = [];
    for (var k in obj) {
      if (Object.prototype.hasOwnProperty.call(obj, k)) {
        parts.push(encodeURIComponent(k) + "=" + encodeURIComponent(obj[k]));
      }
    }
    return parts.join("&");
  }

  // POST a urlencoded body (what axum's Form extractor parses) and expect a small JSON envelope.
  function postForm(url, obj) {
    return fetch(url, {
      method: "POST",
      credentials: "same-origin",
      headers: {
        "Content-Type": "application/x-www-form-urlencoded",
        Accept: "application/json"
      },
      body: encodeForm(obj)
    });
  }

  // Put a button into an in-flight state; returns a restore() closure.
  function busy(btn, label) {
    if (!btn) return function () {};
    var prevText = btn.textContent;
    var prevDisabled = btn.disabled;
    btn.textContent = label;
    btn.disabled = true;
    btn.classList.add("is-busy");
    return function () {
      btn.textContent = prevText;
      btn.disabled = prevDisabled;
      btn.classList.remove("is-busy");
    };
  }

  function sidebarItem(convId) {
    var items = document.querySelectorAll(".conv-item");
    for (var i = 0; i < items.length; i++) {
      if (items[i].getAttribute("data-conv-id") === convId) return items[i];
    }
    return null;
  }

  // --- toast (success / failure feedback) -----------------------------------
  // Text is set via textContent, so any remote/user string is inert.
  function toast(message, kind) {
    var host = document.getElementById("toast-host");
    if (!host) {
      host = document.createElement("div");
      host.id = "toast-host";
      host.className = "toast-host";
      host.setAttribute("role", "status");
      host.setAttribute("aria-live", "polite");
      document.body.appendChild(host);
    }
    var el = document.createElement("div");
    el.className = "toast toast--" + (kind === "err" ? "err" : "ok");
    var dot = document.createElement("span");
    dot.className = "toast__dot";
    dot.setAttribute("aria-hidden", "true");
    var txt = document.createElement("span");
    txt.className = "toast__msg";
    txt.textContent = message;
    el.appendChild(dot);
    el.appendChild(txt);
    host.appendChild(el);
    // Enter on the next frame so the transition runs; auto-dismiss after a short read.
    window.requestAnimationFrame(function () {
      el.classList.add("is-in");
    });
    window.setTimeout(function () {
      el.classList.remove("is-in");
      window.setTimeout(function () {
        if (el.parentNode) el.parentNode.removeChild(el);
      }, 220);
    }, 2600);
  }

  // --- character counters ----------------------------------------------------
  function attachCounter(el) {
    if (!el || el.getAttribute("data-counter") === "on") return;
    var max = parseInt(el.getAttribute("maxlength"), 10);
    if (!max || max <= 0) return;
    el.setAttribute("data-counter", "on");
    var c = document.createElement("span");
    c.className = "charcount";
    c.setAttribute("aria-hidden", "true");
    if (el.parentNode) el.parentNode.insertBefore(c, el.nextSibling);
    var update = function () {
      var n = (el.value || "").length;
      c.textContent = n + " / " + max;
      c.classList.toggle("charcount--warn", n >= Math.floor(max * 0.9));
    };
    el.addEventListener("input", update);
    update();
  }

  function initCounters() {
    var sels = [
      ".composer__input",
      ".customize__input",
      ".knowledge__input",
      ".prompt-editor__input",
      ".prompt-editor__textarea"
    ];
    document.querySelectorAll(sels.join(",")).forEach(attachCounter);
  }

  // --- native-form in-flight feedback ----------------------------------------
  // For the forms we do NOT intercept (customize / knowledge / share / new-chat / regenerate /
  // prompt library), reflect an in-flight "saving…" state on their submit button while the native
  // POST → 303 → GET round-trips. The intercepted forms manage their own busy state.
  function initFormBusy() {
    document.querySelectorAll("form").forEach(function (f) {
      if (f.matches(".composer, .rename, .pin, .delete")) return;
      f.addEventListener("submit", function () {
        var btn = f.querySelector("button[type=submit], button:not([type])");
        if (!btn || btn.disabled) return;
        var label = btn.getAttribute("data-busy") || "Saving…";
        // Defer so the browser still submits (and includes any button value) before we disable it.
        window.setTimeout(function () {
          btn.classList.add("is-busy");
          btn.textContent = label;
          btn.disabled = true;
        }, 0);
      });
    });
  }

  // --- per-message copy (delegated; covers server-re-rendered bubbles) -------
  // Copies the RENDERED message text (textContent), so nothing HTML-active reaches the clipboard.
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

  // --- conversation search (client-side filter) ------------------------------
  function initSearch() {
    var input = document.getElementById("conv-search");
    var list = document.querySelector(".conv-list");
    if (!input || !list) return;
    var items = list.querySelectorAll(".conv-item");
    if (!items.length) return; // nothing to search — leave the box hidden
    var wrap = document.querySelector(".conv-search");
    if (wrap) wrap.hidden = false; // reveal only when JS can actually filter
    var noRes = document.querySelector(".conv-list__noresults");
    var noResQ = document.querySelector(".conv-list__noresults-q");

    function apply() {
      var q = (input.value || "").trim().toLowerCase();
      var shown = 0;
      items.forEach(function (it) {
        var titleEl = it.querySelector(".conv-item__title");
        var title = (titleEl ? titleEl.textContent : "").toLowerCase();
        var match = !q || title.indexOf(q) >= 0;
        it.hidden = !match;
        if (match) shown++;
      });
      if (noRes) {
        noRes.hidden = !(q && shown === 0);
        if (noResQ) noResQ.textContent = input.value;
      }
    }

    input.addEventListener("input", apply);
    input.addEventListener("keydown", function (e) {
      if (e.key === "Escape" || e.keyCode === 27) {
        input.value = "";
        apply();
      }
    });
  }

  // --- optimistic pin / rename / delete --------------------------------------
  function threadConvId() {
    var thread = document.querySelector(".thread");
    return thread ? thread.getAttribute("data-conv-id") : null;
  }

  function resortSidebar() {
    var list = document.querySelector(".conv-list");
    if (!list) return;
    var items = Array.prototype.slice.call(list.querySelectorAll(".conv-item"));
    items
      .map(function (el, i) {
        return { el: el, i: i, p: el.getAttribute("data-pinned") === "true" ? 1 : 0 };
      })
      .sort(function (a, b) {
        return b.p - a.p || a.i - b.i; // pinned first, else keep current (recency) order
      })
      .forEach(function (o) {
        list.appendChild(o.el);
      });
  }

  function applyPinState(convId, pinned) {
    var item = sidebarItem(convId);
    if (item) {
      item.setAttribute("data-pinned", pinned ? "true" : "false");
      var titleEl = item.querySelector(".conv-item__title");
      var existing = item.querySelector(".conv-item__pin");
      if (pinned && !existing && titleEl) {
        var pin = document.createElement("span");
        pin.className = "conv-item__pin";
        pin.title = "Pinned";
        pin.setAttribute("aria-label", "Pinned");
        pin.innerHTML = PIN_SVG; // trusted static constant (see top of file)
        titleEl.insertBefore(pin, titleEl.firstChild);
      } else if (!pinned && existing) {
        existing.parentNode.removeChild(existing);
      }
    }
    resortSidebar();
  }

  function initPin() {
    if (!window.fetch) return; // no fetch → leave the native form POST
    var form = document.querySelector(".thread .pin");
    var convId = threadConvId();
    if (!form || !convId) return;
    var btn = form.querySelector("button");
    form.addEventListener("submit", function (ev) {
      ev.preventDefault();
      var restore = busy(btn, "…");
      postForm("/api/conversations/" + encodeURIComponent(convId) + "/pin.json", {
        csrf_token: csrfToken()
      })
        .then(function (r) { return r.ok ? r.json() : Promise.reject(r); })
        .then(function (data) {
          restore();
          var pinned = !!data.pinned;
          btn.textContent = pinned ? "Unpin" : "Pin";
          applyPinState(convId, pinned);
          toast(pinned ? "Pinned" : "Unpinned", "ok");
        })
        .catch(function () {
          restore();
          toast("Could not update pin", "err");
        });
    });
  }

  function initRename() {
    if (!window.fetch) return;
    var form = document.querySelector(".thread .rename");
    var convId = threadConvId();
    if (!form || !convId) return;
    var input = form.querySelector("input[name=title]");
    var btn = form.querySelector("button");
    form.addEventListener("submit", function (ev) {
      ev.preventDefault();
      var title = (input ? input.value : "").trim();
      if (!title) {
        if (input) {
          input.classList.add("is-invalid");
          input.setAttribute("aria-invalid", "true");
          input.focus();
        }
        toast("Title is required", "err");
        return;
      }
      if (input) {
        input.classList.remove("is-invalid");
        input.removeAttribute("aria-invalid");
      }
      var prev = input ? input.value : "";
      var restore = busy(btn, "Saving…");
      postForm("/api/conversations/" + encodeURIComponent(convId) + "/rename.json", {
        csrf_token: csrfToken(),
        title: title
      })
        .then(function (r) { return r.ok ? r.json() : Promise.reject(r); })
        .then(function (data) {
          restore();
          var t = (data && data.title) || title;
          if (input) input.value = t;
          var h = document.querySelector(".thread__title");
          if (h) h.textContent = t;
          var item = sidebarItem(convId);
          var st = item ? item.querySelector(".conv-item__title") : null;
          if (st) {
            var pin = st.querySelector(".conv-item__pin");
            st.textContent = t;
            if (pin) st.insertBefore(pin, st.firstChild);
          }
          document.title = t + " · Familiar";
          toast("Renamed", "ok");
        })
        .catch(function () {
          restore();
          if (input) input.value = prev; // preserve input on error
          toast("Could not rename", "err");
        });
    });
  }

  function initDelete() {
    if (!window.fetch) return;
    var form = document.querySelector(".thread .delete");
    var convId = threadConvId();
    if (!form || !convId) return;
    var btn = form.querySelector("button");
    form.addEventListener("submit", function (ev) {
      ev.preventDefault();
      if (!window.confirm("Delete this conversation and all of its messages?")) return;
      var restore = busy(btn, "Deleting…");
      postForm("/api/conversations/" + encodeURIComponent(convId) + "/delete.json", {
        csrf_token: csrfToken()
      })
        .then(function (r) { return r.ok ? r.json() : Promise.reject(r); })
        .then(function () {
          var item = sidebarItem(convId);
          if (item && item.parentNode) item.parentNode.removeChild(item);
          toast("Conversation deleted", "ok");
          swapToNextOrEmpty();
        })
        .catch(function () {
          restore();
          toast("Could not delete", "err");
        });
    });
  }

  // After deleting the active conversation, open the next one, or render the empty state in place.
  function swapToNextOrEmpty() {
    var next = document.querySelector(".conv-item");
    if (next) {
      window.location.assign(next.getAttribute("href") || "/");
      return;
    }
    var main = document.querySelector(".chat__main");
    if (!main) {
      window.location.assign("/");
      return;
    }
    while (main.firstChild) main.removeChild(main.firstChild);
    var wrap = document.createElement("div");
    wrap.className = "empty-chat";
    var title = document.createElement("h1");
    title.className = "empty-chat__title";
    title.textContent = "Familiar";
    var sub = document.createElement("p");
    sub.className = "empty-chat__sub";
    sub.textContent = "Your HOLDFAST operator assistant. Open a new chat to begin.";
    var f = document.createElement("form");
    f.method = "post";
    f.action = "/api/conversations";
    var hid = document.createElement("input");
    hid.type = "hidden";
    hid.name = "csrf_token";
    hid.value = csrfToken();
    var b = document.createElement("button");
    b.className = "btn btn-primary";
    b.type = "submit";
    b.textContent = "Start a new chat";
    f.appendChild(hid);
    f.appendChild(b);
    wrap.appendChild(title);
    wrap.appendChild(sub);
    wrap.appendChild(f);
    main.appendChild(wrap);
    if (window.history && window.history.replaceState) {
      window.history.replaceState(null, "", "/");
    }
  }

  // --- prompt insert menu (composer) -----------------------------------------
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
      textarea.dispatchEvent(new Event("input")); // refresh the char counter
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

  // --- streaming composer ----------------------------------------------------
  function nearBottom() {
    return window.innerHeight + window.scrollY >= document.body.scrollHeight - 140;
  }
  function scrollToBottom() {
    window.scrollTo(0, document.body.scrollHeight);
  }

  function initComposer() {
    var form = document.querySelector(".composer");
    if (!form) return; // empty state / prompts page — nothing to enhance.

    setupPromptInsert(form);

    // Feature gate: need fetch + a readable body + a text decoder + urlencoding. Else native POST.
    if (!(window.fetch && window.ReadableStream && window.TextDecoder && window.FormData && window.URLSearchParams)) {
      return;
    }

    var action = form.getAttribute("action") || "";
    var m = action.match(/\/api\/conversations\/([^/]+)\/messages$/);
    if (!m) return;
    var convId = m[1];
    var streamUrl = "/api/conversations/" + convId + "/stream";

    var sendBtn = form.querySelector(".composer__send") || form.querySelector("button[type=submit]");
    var stopBtn = form.querySelector(".composer__stop");

    var liveBubble = null; // the assistant bubble element (carries the streaming caret class).
    var liveBody = null; // its body node we append tokens into.
    var reloaded = false;
    var controller = null; // AbortController so Stop can close the SSE.
    var stopped = false; // set on Stop so an aborted fetch does NOT resubmit.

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
      // Empty/whitespace: let the native POST run so the 400 matches the non-JS path exactly.
      if (!content || !content.trim()) return;

      ev.preventDefault();

      var body = new URLSearchParams(new FormData(form)).toString();
      stopped = false;
      controller = window.AbortController ? new AbortController() : null;
      setStreaming(true);

      fetch(streamUrl, {
        method: "POST",
        body: body,
        credentials: "same-origin",
        headers: {
          "Content-Type": "application/x-www-form-urlencoded",
          Accept: "text/event-stream"
        },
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

    function setStreaming(on) {
      if (sendBtn) sendBtn.disabled = on;
      if (stopBtn) stopBtn.hidden = !on;
    }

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
      liveBubble = bubble("assistant", "Familiar", "");
      liveBubble.classList.add("msg--streaming"); // CSS ::after renders the token caret
      messages.appendChild(liveBubble);
      liveBody = liveBubble.querySelector(".msg__body");
      var textarea = form.querySelector("textarea[name=content]");
      if (textarea) {
        textarea.value = "";
        textarea.dispatchEvent(new Event("input")); // reset the char counter
      }
      scrollToBottom();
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
        // Mid-stream break (incl. a user Stop): the server already persisted — reload, don't resubmit.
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
        var stick = nearBottom();
        liveBody.textContent += obj.t;
        if (stick) scrollToBottom();
      }
    }

    // Reload the canonical, server-sanitized thread (markdown rendered, action cards, regenerate).
    function reload() {
      if (reloaded) return;
      reloaded = true;
      if (liveBubble) liveBubble.classList.remove("msg--streaming");
      window.location.assign("/?c=" + encodeURIComponent(convId));
    }
  }

  // --- boot (script runs at end of <body>, so the DOM is ready) ---------------
  initCounters();
  initFormBusy();
  initSearch();
  initPin();
  initRename();
  initDelete();
  initComposer();
})();
