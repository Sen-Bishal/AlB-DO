// Phase L · Link + form + Navigate client interception.
//
// This module extends bakabox with three Phase-L behaviours:
//
//   1. `<a data-albedo-link>` clicks are intercepted: the browser
//      does not perform the default navigation. Instead the runtime
//      requests the new route's shell + Tier-C patches over the
//      existing WebTransport patches stream, then calls
//      `history.pushState(url)` to update the URL bar.
//
//   2. `<form data-albedo-action>` submits are intercepted: the
//      FormData is serialized to a flat JSON object, bincode-encoded
//      as an `ActionEnvelope`, and POSTed to `/_albedo/action`. The
//      server's response is a binary `OpcodeFrame` which bakabox
//      decodes via the existing frame applier.
//
//   3. The `Navigate { url }` opcode (variant 14, wire v2) is
//      dispatched here: `history.pushState(url)` + route refresh.
//      Server-driven navigation (e.g. a successful login emitting
//      `Navigate { url: "/dashboard" }`) lands without a full reload.
//
// Bakabox stays dumb: this module is "more glue", not "more
// reconciliation". No diffing, no virtual DOM. Every observable state
// change still comes from the server as a binary opcode.
//
// Wiring assumption: the existing bakabox runtime exposes
// `globalThis.__ALBEDO_RUNTIME` with the following surface used here:
//
//   * `applyFrameBytes(uint8)`         — decode + dispatch an OpcodeFrame
//   * `encodeActionEnvelope(envelope)` — bincode-encode an envelope
//   * `requestRouteRefresh(path)`      — refetch shell + patches for `path`
//   * `registerInstructionHandler(name, fn)` — install opcode dispatcher
//   * `hashActionName(name)`           — optional FNV-1a-32 helper
//
// If any of those are missing the install steps log and no-op so a
// partial load does not break the page.

(function installAlbedoPhaseL(globalScope) {
  'use strict';

  const ALBEDO = globalScope.__ALBEDO_RUNTIME;
  if (!ALBEDO) {
    if (globalScope.console && globalScope.console.warn) {
      globalScope.console.warn('ALBEDO Phase-L: __ALBEDO_RUNTIME missing, skipping install');
    }
    return;
  }

  // Match the renderer's stamp attribute names. Kept here as
  // constants so a future renderer rename only needs to update one
  // pair of strings on each side.
  const LINK_ATTR = 'data-albedo-link';
  const FORM_ATTR = 'data-albedo-action';
  // The authored sentinel, mirrors `transforms::form::FORM_ACTION_PREFIX`. A
  // client-rendered island keeps `action="action:NAME"` verbatim (no SSR
  // transform), so the interceptor reads the name from either source.
  const FORM_ACTION_PREFIX = 'action:';
  const ACTION_ENDPOINT = '/_albedo/action';

  // The albedo action name for a form, or `''` if it isn't an action form.
  // Prefers the SSR-stamped `data-albedo-action`; falls back to the raw
  // `action="action:NAME"` sentinel a client-rendered island emits.
  function resolveFormActionName(form) {
    const stamped = form.getAttribute(FORM_ATTR);
    if (stamped) {
      return stamped;
    }
    const raw = form.getAttribute('action');
    if (raw && raw.slice(0, FORM_ACTION_PREFIX.length) === FORM_ACTION_PREFIX) {
      return raw.slice(FORM_ACTION_PREFIX.length);
    }
    return '';
  }

  // bakabox ActionEventKind discriminants — mirrors
  // `dom_render_compiler::ir::action::ActionEventKind`.
  const EVENT_KIND_CLICK = 0;
  const EVENT_KIND_INPUT = 1;
  const EVENT_KIND_SUBMIT = 2;
  // EVENT_KIND_OTHER = 3 (unused on this side; reserved for parity)

  // ── 1. Link click interception ────────────────────────────────

  // The path + query the DOM was last rendered for. A step that only moves
  // the fragment — an in-page anchor, which Chrome reports as a `popstate`
  // too, or Back from `#plans` to the top — stays on the same route, and the
  // browser has already scrolled it. Refreshing the route there re-rendered
  // the whole body for nothing: a request per anchor click, typed input
  // wiped, and the element the fragment names replaced, so `:target` never
  // held.
  let renderedPath = globalScope.location.pathname + globalScope.location.search;

  function pathOf(href) {
    const url = new URL(href, globalScope.location.href);
    return url.pathname + url.search;
  }

  // Capture-phase listener so an inner element's stopPropagation()
  // doesn't lose the Link click before we see it. Match on the
  // closest ancestor carrying `data-albedo-link` so users can wrap
  // arbitrary content (icon + text, etc.) inside the <a> tag.
  document.addEventListener(
    'click',
    function handleAlbedoLinkClick(event) {
      // Honour modifier keys (open in new tab / window) so users
      // never lose normal browser navigation semantics.
      if (
        event.defaultPrevented ||
        event.button !== 0 ||
        event.metaKey ||
        event.ctrlKey ||
        event.shiftKey ||
        event.altKey
      ) {
        return;
      }
      const anchor = event.target && event.target.closest && event.target.closest('a[' + LINK_ATTR + ']');
      if (!anchor) {
        return;
      }
      const href = anchor.getAttribute('href');
      if (!href) {
        return;
      }
      // Only intercept same-origin URLs; external hrefs fall through
      // to the browser's default behaviour.
      let url;
      try {
        url = new URL(href, globalScope.location.href);
      } catch (_err) {
        return;
      }
      if (url.origin !== globalScope.location.origin) {
        return;
      }
      // A fragment on this same page is the browser's to scroll to.
      if (url.hash && url.pathname + url.search === renderedPath) {
        return;
      }
      event.preventDefault();
      navigateToRoute(url.pathname + url.search + url.hash);
    },
    true,
  );

  // Drive a route change end-to-end. Asks the runtime to refresh the
  // current route against the new URL, then updates history. The
  // refresh call already issues the WT request that streams the
  // shell and the Tier-C patches.
  function navigateToRoute(pathWithQuery) {
    renderedPath = pathOf(pathWithQuery);
    const refresh = ALBEDO.requestRouteRefresh
      ? ALBEDO.requestRouteRefresh(pathWithQuery)
      : Promise.resolve();

    Promise.resolve(refresh)
      .then(function applyHistoryEntry() {
        try {
          globalScope.history.pushState({}, '', pathWithQuery);
        } catch (err) {
          // pushState can throw on file:// or about: URLs; the runtime
          // already drove the visible DOM change, so log and continue.
          if (globalScope.console && globalScope.console.warn) {
            globalScope.console.warn('ALBEDO pushState failed', err);
          }
        }
      })
      .catch(function reportRefreshFailure(err) {
        if (globalScope.console && globalScope.console.error) {
          globalScope.console.error('ALBEDO route refresh failed', err);
        }
      });
  }

  // Browser back/forward — translate popstate into a route refresh
  // against the new URL so the rendered DOM matches the URL bar. Only when
  // the route changed: a fragment-only step is left to the browser.
  globalScope.addEventListener('popstate', function onAlbedoPopState() {
    const loc = globalScope.location;
    if (loc.pathname + loc.search === renderedPath) {
      return;
    }
    renderedPath = loc.pathname + loc.search;
    const path = loc.pathname + loc.search + loc.hash;
    if (ALBEDO.requestRouteRefresh) {
      ALBEDO.requestRouteRefresh(path);
    }
  });

  // ── 2. Form submit interception ───────────────────────────────

  // Set by the Navigate handler when a frame sends the page to another origin.
  let leavingPage = false;

  // Capture-phase, like the click handler, so a child element's
  // preventDefault chain can't make us miss the submit.
  document.addEventListener(
    'submit',
    function handleAlbedoFormSubmit(event) {
      if (event.defaultPrevented) {
        return;
      }
      const form = event.target;
      if (!(form instanceof HTMLFormElement)) {
        return;
      }
      // The action name comes from `data-albedo-action` when the SSR renderer
      // rewrote the form, OR straight from the authored `action="action:NAME"`
      // sentinel when the form was rendered CLIENT-SIDE (a Tier-C island's own
      // render doesn't run the server-side attribute transform). Recognizing the
      // sentinel here makes an authored form action work identically whether it
      // was server- or client-rendered — the FNV-1a-32 id is the same either way.
      const actionName = resolveFormActionName(form);
      if (!actionName) {
        return;
      }
      event.preventDefault();
      // A second press while the first is still in flight is swallowed, not
      // queued: it would send the same intention twice.
      if (form.getAttribute('aria-busy') === 'true') {
        return;
      }
      submitAlbedoForm(form, actionName, event.submitter || null);
    },
    true,
  );

  // A plain form — no action name, so the browser posts it itself (the sign-in
  // forms, sign-out) — gets the same in-flight marks, so a stylesheet can show
  // one loading state for every form on the site. Bubble phase, and only if
  // nothing else took the submit.
  //
  // Nothing is DISABLED here, unlike an action's submit: the browser builds
  // what it sends AFTER this event, and a disabled control — the pressed
  // button included — would silently drop out of it. A second press is left
  // to the page's own styles (`pointer-events`), and to the server's
  // double-submit handling, which does not depend on this.
  document.addEventListener('submit', function markPlainFormInFlight(event) {
    if (event.defaultPrevented) {
      return;
    }
    const form = event.target;
    if (!(form instanceof HTMLFormElement) || resolveFormActionName(form)) {
      return;
    }
    if ((form.getAttribute('method') || '').toLowerCase() !== 'post') {
      return;
    }
    let target;
    try {
      target = new URL(form.action, globalScope.location.href);
    } catch (_err) {
      return;
    }
    if (target.origin !== globalScope.location.origin) {
      return;
    }
    form.setAttribute('aria-busy', 'true');
    form.setAttribute('data-albedo-state', 'busy');
    if (event.submitter) {
      event.submitter.setAttribute('data-albedo-pressed', '');
    }
  });

  // Back to a page the browser kept in memory: every mark says "in flight"
  // about a request that already ended, so they all go — and the controls an
  // action's submit disabled come back.
  globalScope.addEventListener('pageshow', function clearStaleInFlight(event) {
    if (!event.persisted) {
      return;
    }
    leavingPage = false;
    document.querySelectorAll('form[data-albedo-state="busy"]').forEach(function clear(form) {
      form.removeAttribute('aria-busy');
      form.removeAttribute('data-albedo-state');
    });
    document.querySelectorAll('[data-albedo-pressed]').forEach(function unpress(el) {
      el.removeAttribute('data-albedo-pressed');
    });
    document.querySelectorAll('[data-albedo-held]').forEach(function release(el) {
      el.removeAttribute('data-albedo-held');
      el.disabled = false;
    });
  });

  // T-0058 · a form whose action succeeded is cleared, as it is without
  // JavaScript: there the browser posts, the server redirects back, and the
  // page arrives with an empty form. Without this, with JavaScript on, a "post
  // a note" box still held the note it had just posted.
  //
  // Success is what the reader sees: the frame has been applied and no field
  // error inside the form has text. A refused submit keeps what was typed, so
  // it can be fixed rather than typed again. `reset()` restores each field's
  // server-rendered default — a hidden input or a pre-filled field comes back
  // as a fresh page would show it — and leaves the `{ ok }` message, which is
  // not a field. A form that should keep its values (an edit form showing what
  // was saved) says `data-albedo-keep`.
  //
  // Where the verdict lands is not always inside this form. A field's error
  // sink id is derived from the action and the field, not the form, so two
  // forms for one action share ids and the frame writes to whichever node the
  // runtime mapped for that id — possibly the other form's. So the verdict is
  // read from that node (`nodeById`): every submit of the action rewrites all
  // of its field sinks there, clearing those it did not fill, so it holds this
  // submit's word and nothing older. Not any sink that merely shares the id: a
  // no-JS submit's carried error is filled into the FIRST such sink, which no
  // later frame touches (T-0059). And a form with no error sinks at all — one
  // rendered in a list row, where the server does not project field errors —
  // cannot show a refusal, so it is never cleared: keeping a draft is the
  // mistake that costs nothing.
  function errorShown(sink) {
    return (sink.textContent || '').trim() !== '';
  }

  function refusedAt(sink) {
    const id = typeof sink.getAttribute === 'function' ? sink.getAttribute('data-albedo-id') : null;
    if (!id || !/^[0-9]+$/.test(id)) {
      return errorShown(sink);
    }
    if (typeof ALBEDO.nodeById === 'function') {
      const written = ALBEDO.nodeById(id);
      return errorShown(written || sink);
    }
    // A runtime without the lookup: any sink sharing the id may hold the word.
    if (errorShown(sink)) {
      return true;
    }
    const twins = document.querySelectorAll('[data-albedo-error][data-albedo-id="' + id + '"]');
    for (let i = 0; i < twins.length; i++) {
      if (errorShown(twins[i])) {
        return true;
      }
    }
    return false;
  }

  function clearAfterSuccess(form) {
    if (form.hasAttribute('data-albedo-keep')) {
      return;
    }
    const errors = form.querySelectorAll('[data-albedo-error]');
    if (errors.length === 0) {
      return;
    }
    for (let i = 0; i < errors.length; i++) {
      if (refusedAt(errors[i])) {
        return;
      }
    }
    // A control named or identified as `reset` shadows the instance method.
    HTMLFormElement.prototype.reset.call(form);
  }

  // Serialize a form to a flat JSON object, encode the action
  // envelope, POST it, then hand the response bytes back to the
  // bakabox frame applier so any returned `SetText` / `Navigate` /
  // `SlotSet` opcodes land in the DOM.
  // APERTURE A3 · a fresh intent token per SUBMIT, not per render.
  //
  // The renderer stamps one `_albedo_intent` per page render, which is exactly
  // right for the no-JS path — there, every submit IS a fresh render, and an
  // `F5` resend replays the same token so the workflow resumes instead of
  // running twice.
  //
  // 🔴 With JavaScript there is no reload, so the stamped value would be shared
  // by every submit until the next render — including by the SAME action on
  // different rows. Deleting row 1 and then row 2 would send one workflow id
  // twice, and the second delete would be answered from the first's recorded
  // result: the row simply would not go. Found by reading the served markup and
  // noticing both forms on the page carried one token.
  //
  // So the client mints its own per submit. On a retry of that same submit it
  // would reuse it — which is the case the whole mechanism exists for — and the
  // stamped value stays the no-JS path's business.
  function mintIntentToken() {
    if (globalThis.crypto && typeof globalThis.crypto.randomUUID === 'function') {
      return globalThis.crypto.randomUUID().replace(/-/g, '');
    }
    // No `crypto` (an old browser, or an insecure origin): a token that only
    // has to be unique within one tab's lifetime.
    return (
      'f' +
      Date.now().toString(16) +
      Math.random().toString(16).slice(2, 10)
    );
  }

  function submitAlbedoForm(form, actionName, submitter) {
    const payload = serializeFormToJson(form, mintIntentToken(), submitter);
    const actionId = resolveActionId(actionName);

    // `encodeActionEnvelope` (bincode.js) reads camelCase `actionId` /
    // `eventKind` — the same shape runtime.js's own event dispatcher uses. The
    // snake_case keys this once passed made the encoder throw
    // ("actionId … got undefined") synchronously inside the submit listener, so
    // no form action ever reached the wire. `payload` is already UTF-8 JSON
    // bytes from `serializeFormToJson`.
    const envelopeBytes = ALBEDO.encodeActionEnvelope({
      actionId: actionId >>> 0,
      eventKind: EVENT_KIND_SUBMIT,
      payload: payload,
    });

    // A form already carries its `_csrf` token in the serialized payload
    // (the hidden input the renderers stamp), but attach the header too
    // so every action POST — form, click, input — presents the token the
    // same way. The server gate checks the `x-albedo-csrf` header first
    // and falls back to the payload field, so this is belt-and-suspenders,
    // not a second source of truth. Token comes from the global the
    // streaming shell publishes.
    // `accept` is what distinguishes this caller from a browser's own submit.
    // The server's form endpoint (`/_albedo/action/{name}`, used when no JS ran)
    // answers a redirect by default and an opcode frame only to a caller that
    // asks for one — so declaring it here is what would let this function move
    // onto that URL unchanged. It is inert on the envelope endpoint below, and
    // that is fine: stating what you can handle is not conditional on the peer
    // currently caring.
    const formHeaders = {
      'content-type': 'application/octet-stream',
      accept: 'application/octet-stream',
    };
    const csrfToken = globalScope.__ALBEDO_CSRF__;
    if (typeof csrfToken === 'string' && csrfToken) {
      formHeaders['x-albedo-csrf'] = csrfToken;
    }

    // The form's lifecycle, stated on the form itself so a stylesheet — not
    // app code — can show it: `aria-busy` + `data-albedo-state="busy"` while in
    // flight (submit controls disabled, so a second press has nothing to
    // press), `data-albedo-state="failed"` when the request never produced a
    // frame, and neither once it did. What the ACTION said — `{ error }`,
    // `{ ok }` — arrives in the frame and lands in the form's own sinks; this
    // only covers the case where nothing arrived to say it. Before this, that
    // case was a console line: the reader clicked and saw nothing, either way.
    // Disabled only after serializing, because disabled fields are not sent.
    const controls = Array.prototype.filter.call(form.elements, function isLiveSubmit(el) {
      return (el.type === 'submit' || el.type === 'image') && !el.disabled;
    });
    function settle(state) {
      form.removeAttribute('aria-busy');
      controls.forEach(function enable(el) {
        el.disabled = false;
        el.removeAttribute('data-albedo-held');
      });
      if (submitter) {
        submitter.removeAttribute('data-albedo-pressed');
      }
      if (state) {
        form.setAttribute('data-albedo-state', state);
      } else {
        form.removeAttribute('data-albedo-state');
      }
    }
    form.setAttribute('aria-busy', 'true');
    form.setAttribute('data-albedo-state', 'busy');
    // Which button — so the loading state shows on the one that was pressed.
    if (submitter) {
      submitter.setAttribute('data-albedo-pressed', '');
    }
    controls.forEach(function disable(el) {
      el.disabled = true;
      el.setAttribute('data-albedo-held', '');
    });

    fetch(ACTION_ENDPOINT, {
      method: 'POST',
      headers: formHeaders,
      body: envelopeBytes,
      credentials: 'same-origin',
    })
      .then(function handleResponse(response) {
        if (!response.ok) {
          // 400 / 403 / 404 / 500: surface but do not throw. The body
          // may still carry useful opcodes for validation failures
          // (those come back on the success path; this branch covers
          // genuine transport errors).
          if (globalScope.console && globalScope.console.warn) {
            globalScope.console.warn('ALBEDO form submit non-ok', response.status);
          }
          return null;
        }
        return response.arrayBuffer();
      })
      .then(function applyFrame(buffer) {
        if (!buffer) {
          settle('failed');
          return;
        }
        if (typeof ALBEDO.applyFrameBytes !== 'function') {
          settle('failed');
          return;
        }
        ALBEDO.applyFrameBytes(new Uint8Array(buffer));
        // The frame sent the page to another origin (a checkout, a billing
        // portal): the request is not over until that page arrives, so the
        // form stays in flight rather than looking idle for the second the
        // next page takes. `pageshow` clears it if the reader comes back.
        if (leavingPage) {
          return;
        }
        settle(null);
        clearAfterSuccess(form);
      })
      .catch(function reportFormFailure(err) {
        settle('failed');
        if (globalScope.console && globalScope.console.error) {
          globalScope.console.error('ALBEDO form submit failed', err);
        }
      });
  }

  // Walk a form's elements and produce a JSON `{field: value}` object
  // serialized as UTF-8 bytes. Multi-select and same-name checkbox
  // groups collapse into arrays. File inputs are skipped — they need
  // a multipart path that this Stage 1 envelope can't carry yet.
  // `submitter` is the button that was pressed, when there was one. Only IT
  // contributes its `name=value` — the rule the browser applies to a JS-less
  // submit, so `<button name="intent" value="cancel">` beside a sibling
  // `value="change"` sends the one that was clicked either way. Before this,
  // every named <button> was appended regardless, so the payload said
  // whichever came last, and the same form did different things with
  // JavaScript on and off.
  function serializeFormToJson(form, intentToken, submitter) {
    const out = Object.create(null);

    const elements = form.elements;
    for (let i = 0; i < elements.length; i++) {
      const el = elements[i];
      const name = el.name;
      if (!name) continue;
      if (el.disabled) continue;
      const tag = (el.tagName || '').toLowerCase();
      const type = (el.type || '').toLowerCase();

      if (tag === 'input' && type === 'file') {
        // Stage 2: file uploads via multipart envelope.
        continue;
      }
      const isSubmitControl =
        (tag === 'input' && (type === 'submit' || type === 'image')) ||
        (tag === 'button' && (type === 'submit' || type === ''));
      if (isSubmitControl) {
        if (el === submitter) appendField(out, name, el.value);
        continue;
      }
      if (tag === 'button') {
        // `type="button"` / `type="reset"` are never submitted.
        continue;
      }
      if (tag === 'input' && (type === 'checkbox' || type === 'radio')) {
        if (!el.checked) continue;
        // A checkbox with no explicit `value` defaults to "on" in the
        // browser; surface that as a true boolean to match the
        // server-side `FormFieldKind::Boolean` decode.
        const value = el.value === 'on' || el.value === '' ? true : el.value;
        appendField(out, name, value);
        continue;
      }
      if (tag === 'select' && el.multiple) {
        const values = [];
        const opts = el.options;
        for (let j = 0; j < opts.length; j++) {
          if (opts[j].selected) values.push(opts[j].value);
        }
        out[name] = values;
        continue;
      }
      appendField(out, name, el.value);
    }
    // 🪤 AFTER the loop, not before it. The form carries a hidden
    // `_albedo_intent` input — that is how the no-JS path gets one — so writing
    // the mint first would have it overwritten by the very value it exists to
    // replace, and every submit on a page would share one token again. The
    // first draft of this did exactly that, with a comment claiming otherwise.
    if (intentToken) out['_albedo_intent'] = intentToken;
    const json = JSON.stringify(out);
    return new TextEncoder().encode(json);
  }

  // Append a `(name, value)` pair, coalescing repeated names into
  // arrays so a multi-value form field (multiple same-name
  // checkboxes, for example) doesn't silently overwrite.
  function appendField(target, name, value) {
    if (Object.prototype.hasOwnProperty.call(target, name)) {
      const existing = target[name];
      if (Array.isArray(existing)) {
        existing.push(value);
      } else {
        target[name] = [existing, value];
      }
    } else {
      target[name] = value;
    }
  }

  // Compute the wire `action_id` for a form's action name. Prefer
  // the runtime's helper (if it carries a different hash family in
  // future); fall back to the inline FNV-1a-32 below so forms can
  // submit before bootstrap completes.
  function resolveActionId(actionName) {
    if (typeof ALBEDO.hashActionName === 'function') {
      return ALBEDO.hashActionName(actionName) >>> 0;
    }
    return fnv1a32(actionName) >>> 0;
  }

  // ── 3. Navigate opcode handler ────────────────────────────────

  // Bakabox's frame applier dispatches each decoded opcode through a
  // registered handler map. Register the Navigate handler here so
  // server-driven navigation (e.g. a successful login emitting
  // `Navigate { url: "/dashboard" }`) updates history and triggers a
  // route refresh through the same code path as a Link click.
  if (typeof ALBEDO.registerInstructionHandler === 'function') {
    ALBEDO.registerInstructionHandler('Navigate', function onNavigateOpcode(instr) {
      const url = instr && instr.url;
      if (typeof url !== 'string' || url.length === 0) {
        return;
      }
      // Another origin — a checkout page, an identity provider, allowed by the
      // app's `redirects` (the server refused anything else before this frame
      // was sent). A route refresh cannot render a page this app does not
      // serve, so it is a real navigation.
      let target;
      try {
        target = new URL(url, globalScope.location.href);
      } catch (_err) {
        return;
      }
      if (target.origin !== globalScope.location.origin) {
        leavingPage = true;
        globalScope.location.assign(target.href);
        return;
      }
      navigateToRoute(target.pathname + target.search + target.hash);
    });
  }

  // ── Hashing fallback ──────────────────────────────────────────

  // Replicates `runtime::eval::component::fnv1a_32`. Used when the
  // runtime hasn't exposed `hashActionName` yet — the same BYTES as the
  // server's hash, which are UTF-8. 🔴 This hashed `charCodeAt(i)`, a UTF-16
  // code unit, which agrees with UTF-8 on ASCII only.
  function fnv1a32(name) {
    const bytes = new TextEncoder().encode(name);
    let hash = 0x811c9dc5 >>> 0;
    for (let i = 0; i < bytes.length; i++) {
      hash = (hash ^ bytes[i]) >>> 0;
      hash = Math.imul(hash, 0x01000193) >>> 0;
    }
    return hash >>> 0;
  }
})(typeof window !== 'undefined' ? window : globalThis);
