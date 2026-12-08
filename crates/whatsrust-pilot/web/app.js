// whatsrust pilot web UI. No framework, no build step; served from the pilot binary.
// All text from chats is inserted with textContent, never as HTML.
"use strict";

const INTENT_LABELS = {
  needs_reply: "needs reply",
  question_about_project: "question",
  request_change: "change request",
};

const state = {
  inbox: null,
  route: { view: "inbox" },
  chat: null,
  // Text being edited in the reply box survives live refreshes until sent or discarded.
  compose: { jid: null, text: "", dirty: false },
  collapsed: new Set(JSON.parse(localStorage.getItem("collapsed") || "[]")),
  // Audio messages sent to the daemon for transcription, so the button stays busy across re-renders.
  transcribing: new Set(),
};

// ---- helpers ---------------------------------------------------------------------------

function h(tag, attrs, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === null || v === undefined || v === false) continue;
    if (k === "class") el.className = v;
    else if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else el.setAttribute(k, v === true ? "" : v);
  }
  for (const c of children.flat(Infinity)) {
    if (c === null || c === undefined || c === false) continue;
    el.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return el;
}

async function api(path, body) {
  const opts = { credentials: "same-origin", headers: {} };
  if (body !== undefined) {
    opts.method = "POST";
    opts.headers = { "Content-Type": "application/json", "X-Pilot": "1" };
    opts.body = JSON.stringify(body);
  }
  const res = await fetch(path, opts);
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
  return data;
}

function fmtTime(ts) {
  if (!ts) return "";
  const d = new Date(ts * 1000);
  const now = new Date();
  const sameDay = d.toDateString() === now.toDateString();
  return sameDay
    ? d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
    : d.toLocaleDateString([], { day: "2-digit", month: "short" }) + " " +
      d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

function chatName(c) {
  return c.name || c.jid.split("@")[0];
}

function intentBadge(intent) {
  if (!intent || intent === "none") return null;
  return h("span", { class: `badge intent-${intent}` }, INTENT_LABELS[intent] || intent);
}

function needsAttention(c) {
  return c.unread > 0 || (c.intent && c.intent !== "none");
}

function chatHref(jid) {
  return "#/chat/" + encodeURIComponent(jid);
}

// ---- inbox -----------------------------------------------------------------------------

async function loadInbox() {
  try {
    state.inbox = await api("/api/inbox");
    renderInbox();
    auditBadge(state.inbox.failed_sends_24h || 0);
  } catch (e) {
    document.getElementById("inbox").replaceChildren(h("p", { class: "error pad" }, e.message));
  }
}

function renderInbox() {
  const box = document.getElementById("inbox");
  if (!state.inbox) return;
  const q = document.getElementById("search").value.trim().toLowerCase();
  const only = document.getElementById("only-attention").checked;
  const current = state.route.view === "chat" ? state.route.jid : null;

  const groups = state.inbox.groups.map((g) => {
    const key = g.project ? g.project.id : "__unassigned";
    const chats = g.chats.filter((c) => {
      if (only && !needsAttention(c)) return false;
      if (!q) return true;
      return [c.name, c.jid, c.summary].some((s) => s && s.toLowerCase().includes(q));
    });
    if (!chats.length && (q || only || !g.project)) {
      if (!g.project && !q && !only) {
        // keep an empty Unassigned header so it is clear nothing is waiting there
      } else return null;
    }
    const collapsed = state.collapsed.has(key) && !q;
    const unread = chats.reduce((n, c) => n + (c.unread || 0), 0);
    const title = g.project ? g.project.name : "Unassigned";
    const header = h(
      "button",
      {
        class: "group-head" + (g.project ? "" : " unassigned"),
        onclick: () => {
          state.collapsed.has(key) ? state.collapsed.delete(key) : state.collapsed.add(key);
          localStorage.setItem("collapsed", JSON.stringify([...state.collapsed]));
          renderInbox();
        },
      },
      h("span", { class: "caret" }, collapsed ? "▸" : "▾"),
      h("span", { class: "group-title" }, title),
      g.project && !g.project.configured ? h("span", { class: "muted small" }, " (not in config)") : null,
      h("span", { class: "group-count" }, unread ? `${unread} new · ${chats.length}` : String(chats.length)),
    );
    const list = collapsed
      ? null
      : h(
          "ul",
          { class: "chat-list" },
          chats.length
            ? chats.map((c) => chatItem(c, c.jid === current))
            : h("li", { class: "muted small pad" }, "No chats"),
        );
    return h("section", { class: "group" }, header, list);
  });
  const shown = groups.filter(Boolean);
  box.replaceChildren(...(shown.length ? shown : [h("p", { class: "muted pad" }, "No chats match.")]));
}

function chatItem(c, active) {
  return h(
    "li",
    {},
    h(
      "a",
      { class: "chat-item" + (active ? " active" : "") + (c.unread ? " has-unread" : ""), href: chatHref(c.jid) },
      h(
        "div",
        { class: "row" },
        h("span", { class: "chat-name" }, c.is_group ? "👥 " : "", chatName(c)),
        h("span", { class: "time" }, fmtTime(c.last_message_at)),
      ),
      h(
        "div",
        { class: "row" },
        h("span", { class: "summary-line" }, c.summary || (c.triaged ? "" : "not summarized yet")),
        h(
          "span",
          { class: "badges" },
          !c.project_id && c.suggested ? h("span", { class: "badge suggest", title: "AI suggestion below the confidence threshold" }, `${c.suggested.id}?`) : null,
          intentBadge(c.intent),
          c.unread ? h("span", { class: "badge unread" }, String(c.unread)) : null,
        ),
      ),
    ),
  );
}

// ---- chat view -------------------------------------------------------------------------

async function loadChat(jid, { keepScroll = false } = {}) {
  const main = document.getElementById("main");
  const scroller = main.querySelector(".messages");
  const atBottom = scroller ? scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 40 : true;
  try {
    const data = await api("/api/chat?jid=" + encodeURIComponent(jid));
    if (state.route.view !== "chat" || state.route.jid !== jid) return;
    state.chat = data;
    renderChat(data, keepScroll && !atBottom ? scroller.scrollTop : null);
  } catch (e) {
    main.replaceChildren(h("p", { class: "error pad" }, e.message));
  }
}

function renderChat(data, scrollTop) {
  const c = data.chat;
  const main = document.getElementById("main");

  const select = h(
    "select",
    { onchange: (e) => setProject(c.jid, e.target.value), "aria-label": "Project" },
    h("option", { value: "" }, "Unassigned"),
    data.projects.map((p) => h("option", { value: p.id, selected: p.id === c.project_id }, p.name)),
    c.project_id && !data.projects.some((p) => p.id === c.project_id)
      ? h("option", { value: c.project_id, selected: true }, `${c.project_id} (not in config)`)
      : null,
  );
  const source = c.project_id
    ? h("span", { class: "muted small" }, `${c.project_source || "?"}${data.project_confidence != null ? " · " + data.project_confidence.toFixed(2) : ""}`)
    : c.suggested
      ? h(
          "button",
          { class: "link small", title: "Accept the AI suggestion", onclick: () => setProject(c.jid, c.suggested.id) },
          `suggested: ${c.suggested.id} (${(c.suggested.confidence || 0).toFixed(2)}) — accept`,
        )
      : null;

  const triageBtn = h("button", { class: "btn", onclick: (e) => retriage(c.jid, e.target) }, "Re-triage");

  const header = h(
    "div",
    { class: "chat-head" },
    h("div", {}, h("h2", {}, chatName(c)), h("div", { class: "muted small" }, c.jid)),
    h("div", { class: "chat-actions" }, select, source, triageBtn),
  );

  const msgs = h(
    "div",
    { class: "messages" },
    data.messages.length === 100
      ? h("button", { class: "link small older", onclick: () => loadOlder(c.jid) }, "Load older messages")
      : null,
    data.messages.map(messageEl),
  );

  const s = data.summary;
  const side = h(
    "div",
    { class: "side" },
    composer(data),
    h("h3", {}, "Summary ", intentBadge(s ? s.intent : c.intent)),
    s
      ? [
          h("p", { class: "summary" }, s.text),
          s.open_items.length
            ? [h("h3", {}, "Open items"), h("ul", { class: "open-items" }, s.open_items.map(openItem))]
            : h("p", { class: "muted small" }, "No open items."),
          h(
            "p",
            { class: "muted small" },
            `v${s.versions} · ${s.full ? "full" : "incremental"} · up to ${fmtTime(s.last_message_ts)} · ${s.model}`,
          ),
        ]
      : h("p", { class: "muted" }, "Not summarized yet. Use Re-triage to summarize now."),
    recapBox(c.jid),
    askBox(data),
  );

  main.replaceChildren(h("div", { class: "chat" }, header, h("div", { class: "chat-body" }, msgs, side)));
  if (scrollTop === null || scrollTop === undefined) msgs.scrollTop = msgs.scrollHeight;
  else msgs.scrollTop = scrollTop;
}

function messageEl(m) {
  let text = m.text;
  if (m.revoked) text = "deleted";
  return h(
    "div",
    { class: "msg" + (m.from_me ? " me" : "") + (m.revoked ? " revoked" : "") },
    h(
      "div",
      { class: "msg-meta" },
      h("span", { class: "sender" }, m.sender),
      h("span", { class: "time", title: `Message ID: ${m.id} (click to copy)`, onclick: (e) => copyId(m.id, e.target) }, fmtTime(m.ts)),
    ),
    h("div", { class: "msg-text" }, text || `[${m.kind}]`),
    m.transcript && !m.revoked ? h("div", { class: "msg-transcript", title: "Transcript" }, m.transcript) : null,
    m.kind === "audio" && !m.transcript && !m.revoked ? transcribeButton(m.id) : null,
    m.edited && !m.revoked ? h("div", { class: "muted small" }, "edited") : null,
  );
}

function transcribeButton(id) {
  const busy = state.transcribing.has(id);
  return h(
    "button",
    { class: "btn small msg-action", disabled: busy, onclick: (e) => transcribe(id, e.target) },
    busy ? "Transcribing…" : "Transcribe",
  );
}

async function transcribe(id, btn) {
  state.transcribing.add(id);
  btn.disabled = true;
  btn.textContent = "Transcribing…";
  try {
    await api("/api/message/transcribe", { id });
  } catch (e) {
    state.transcribing.delete(id);
    btn.disabled = false;
    btn.textContent = "Transcribe";
    alert(`Transcription failed: ${e.message}`);
  }
}

async function copyId(id, el) {
  try {
    await navigator.clipboard.writeText(id);
    const old = el.textContent;
    el.textContent = "ID copied";
    setTimeout(() => (el.textContent = old), 1200);
  } catch {
    prompt("Message ID", id);
  }
}

function openItem(i) {
  const who = i.who === "me" ? "me" : i.who === "them" ? "them" : null;
  return h(
    "li",
    {},
    h("span", { class: `badge kind-${i.kind}` }, i.kind),
    who ? h("span", { class: "muted small" }, ` ${who} · `) : " ",
    i.text,
  );
}

async function loadOlder(jid) {
  const first = state.chat && state.chat.messages[0];
  if (!first) return;
  const data = await api(`/api/chat?jid=${encodeURIComponent(jid)}&before=${first.ts}`);
  const box = document.querySelector(".messages");
  const prevHeight = box.scrollHeight;
  const older = box.querySelector(".older");
  if (older) older.remove();
  state.chat.messages = data.messages.concat(state.chat.messages);
  box.prepend(
    data.messages.length === 100
      ? h("button", { class: "link small older", onclick: () => loadOlder(jid) }, "Load older messages")
      : "",
    ...data.messages.map(messageEl),
  );
  box.scrollTop = box.scrollHeight - prevHeight;
}

// ---- agent jobs --------------------------------------------------------------------------

const JOB_ICONS = { queued: "⏳", running: "▶", done: "✓", failed: "!", cancelled: "■" };

function jobStatus(status) {
  return h("span", { class: `badge job-${status}` }, `${JOB_ICONS[status] || ""} ${status}`);
}

function duration(j) {
  if (!j.started_at) return "";
  const secs = (j.finished_at || Math.floor(Date.now() / 1000)) - j.started_at;
  return secs < 60 ? `${secs}s` : `${Math.floor(secs / 60)}m ${secs % 60}s`;
}

const STUCK_SECS = 10 * 60;

// A job queued for a long time: the worker is busy with another job (one at a time,
// and one fix per project) or the pilot is not running its job worker.
function stuck(j) {
  return j.status === "queued" && Math.floor(Date.now() / 1000) - j.created_at > STUCK_SECS;
}

function retryButton(j) {
  if (j.status !== "failed" && j.status !== "cancelled") return null;
  return h("button", {
    class: "btn",
    title: "Queue the same request again, with the project's current agent",
    onclick: async (e) => {
      e.target.disabled = true;
      try {
        const r = await api("/api/job/retry", { id: j.id });
        location.hash = `#/job/${r.id}`;
      } catch (err) {
        e.target.disabled = false;
        alert(err.message);
      }
    },
  }, "Retry");
}

function clipText(s, n) {
  return s.length > n ? s.slice(0, n) + "…" : s;
}

// Typed text survives the live re-renders: it is kept in state until submitted.
state.asks = {};

function askInput(key, placeholder) {
  return h("textarea", {
    class: "ask-input",
    rows: 3,
    placeholder,
    oninput: (e) => { state.asks[key] = e.target.value; },
  }, state.asks[key] || "");
}

// kind "ask": read-only question; "fix": the agent changes the code and opens a pull request.
async function submitAsk(key, body, btn, kind = "ask") {
  const text = (state.asks[key] || "").trim();
  if (!text) return;
  if (kind === "fix" && !confirm("Start a fix job? The agent will change the code on a new branch, push it and open a pull request for you to review. Nothing is merged.")) return;
  btn.disabled = true;
  try {
    const r = kind === "fix"
      ? await api("/api/job/fix", { ...body, task: text })
      : await api("/api/job/ask", { ...body, question: text });
    state.asks[key] = "";
    location.hash = `#/job/${r.id}`;
  } catch (e) {
    alert("Could not start the job: " + e.message);
    btn.disabled = false;
  }
}

// Chat view: ask the chat's project agent; the answer becomes this chat's draft.
function askBox(data) {
  const c = data.chat;
  const jobs = data.jobs || [];
  if (!data.agent && !jobs.length) return null;
  const key = "chat:" + c.jid;
  return h(
    "div",
    { class: "recap-box keep-focus" },
    h("h3", {}, "Ask the project agent"),
    data.agent
      ? [
          h("p", { class: "muted small" }, `${data.agent} reads ${c.project_id} (read-only) and answers; the answer becomes this chat's draft.`),
          askInput(key, "Question, e.g. does the app support exporting to PDF?"),
          h(
            "div",
            { class: "controls" },
            h("button", { class: "btn", onclick: (e) => submitAsk(key, { jid: c.jid, project: c.project_id }, e.target) }, "Ask"),
            data.fix
              ? h("button", { class: "btn", title: "Change the code and open a pull request, with this chat as context", onclick: (e) => submitAsk(key, { jid: c.jid, project: c.project_id }, e.target, "fix") }, "Fix → PR")
              : null,
          ),
        ]
      : h("p", { class: "muted small" }, "This chat's project has no agent."),
    jobs.length
      ? h("ul", { class: "job-mini" }, jobs.map((j) =>
          h("li", {}, jobStatus(j.status), " ", h("a", { href: `#/job/${j.id}` }, `#${j.id} ${clipText(j.question, 50)}`))))
      : null,
  );
}

async function renderJobs() {
  const main = document.getElementById("main");
  try {
    const d = await api("/api/jobs");
    const key = "new";
    if (!d.projects.some((p) => p.id === state.askProject)) state.askProject = d.projects.length ? d.projects[0].id : null;
    const selected = d.projects.find((p) => p.id === state.askProject);
    const canFix = !!(selected && selected.fix);
    const form = d.projects.length
      ? h(
          "div",
          { class: "keep-focus" },
          h("h3", {}, "New job"),
          h(
            "div",
            { class: "controls" },
            h(
              "select",
              { onchange: (e) => { state.askProject = e.target.value; renderJobs(); }, "aria-label": "Project" },
              d.projects.map((p) => h("option", { value: p.id, selected: p.id === state.askProject }, `${p.name} · ${p.agent}`)),
            ),
          ),
          askInput(key, canFix ? "A question about the project, or a change to make" : "What do you want to know about the project?"),
          h(
            "div",
            { class: "controls" },
            h("button", { class: "btn", onclick: (e) => submitAsk(key, { project: state.askProject }, e.target) }, "Ask"),
            canFix
              ? h("button", { class: "btn", title: `Change the code on a new branch from ${selected.base} and open a pull request`, onclick: (e) => submitAsk(key, { project: state.askProject }, e.target, "fix") }, "Fix → PR")
              : null,
          ),
          h(
            "p",
            { class: "muted small" },
            canFix
              ? `Ask: read-only answer. Fix → PR: the agent edits a fresh branch from ${selected.base}; the pilot runs the tests, pushes it and opens a pull request. Nothing is merged.`
              : "Ask: read-only answer. Fix jobs need pr = { enabled = true } on the project in pilot.toml.",
          ),
        )
      : h("p", { class: "muted" }, "No project has an agent. Set agent = \"claude\" (or codex, agy) on a project in pilot.toml.");
    const rows = d.jobs.map((j) =>
      h(
        "tr",
        {},
        h("td", {}, h("a", { href: `#/job/${j.id}` }, `#${j.id}`)),
        h("td", {}, jobStatus(j.status), stuck(j) ? h("span", { class: "warn small", title: "Queued for more than 10 minutes" }, " ⚠ waiting") : null),
        h("td", {}, j.kind),
        h("td", {}, j.project.name),
        h("td", {}, j.agent),
        h(
          "td",
          {},
          clipText(j.question, 80),
          j.chat_name ? h("div", { class: "muted small" }, "chat: " + j.chat_name) : null,
          j.pr_url ? h("div", { class: "small" }, h("a", { href: j.pr_url, target: "_blank", rel: "noopener noreferrer" }, "pull request")) : null,
        ),
        h("td", { class: "muted small" }, fmtTime(j.created_at)),
        h("td", { class: "num" }, duration(j)),
      ),
    );
    main.replaceChildren(
      h(
        "div",
        { class: "page" },
        h("h2", {}, "Jobs"),
        h("p", { class: "muted" }, "Coding agents working on your projects in throwaway copies of the code: questions answered read-only, fixes delivered as pull requests."),
        form,
        h("h3", {}, "Recent"),
        d.jobs.some(stuck)
          ? h("div", { class: "warn-box" }, "Some jobs have been queued for more than 10 minutes. Jobs run one at a time (and one fix per project), so a long job holds the others; cancel it if it is stuck. If nothing is running, check that the pilot is up and look at its log.")
          : null,
        rows.length
          ? h("table", { class: "grid" }, h("tr", {}, ["", "Status", "Kind", "Project", "Agent", "Request", "Created", "Time"].map((t) => h("th", {}, t))), rows)
          : h("p", { class: "muted" }, "No jobs yet."),
      ),
    );
  } catch (e) {
    main.replaceChildren(h("p", { class: "error pad" }, e.message));
  }
}

async function renderJob(id) {
  const main = document.getElementById("main");
  try {
    const { job: j, events } = await api(`/api/job?id=${id}`);
    const active = j.status === "queued" || j.status === "running";
    const key = "follow:" + j.id;
    const cancel = active
      ? h("button", { class: "btn", onclick: async (e) => { e.target.disabled = true; await api("/api/job/cancel", { id: j.id }); renderJob(id); } }, "Cancel")
      : null;
    const fix = j.kind === "fix";
    const TESTS = { passed: "passed", failed: "failed (the PR is a draft)", none: "no test command" };
    const pr = j.pr_url
      ? h("p", { class: "pr-link" }, "Pull request: ", h("a", { href: j.pr_url, target: "_blank", rel: "noopener noreferrer" }, j.pr_url), h("span", { class: "muted small" }, " · review it on GitHub; the pilot never merges."))
      : null;
    const answer = j.reply
      ? [
          h("h3", {}, fix ? "What the agent did" : "Answer"),
          h("p", { class: "summary answer" }, j.reply),
          j.draft_id && j.chat_jid
            ? h("p", { class: "small" }, "Saved as a draft for ", h("a", { href: `#/chat/${encodeURIComponent(j.chat_jid)}` }, j.chat_name || j.chat_jid), " (not sent).")
            : null,
          j.notes ? [h("h3", {}, "Notes for you"), h("p", { class: "summary muted" }, j.notes)] : null,
        ]
      : null;
    const followUp = !active && !fix
      ? h(
          "div",
          { class: "keep-focus" },
          h("h3", {}, "Follow up"),
          h("p", { class: "muted small" }, j.has_session ? "Continues the same agent conversation." : "Starts a new agent conversation with this question and answer as context."),
          askInput(key, "Another question about the same topic"),
          h("div", { class: "controls" }, h("button", { class: "btn", onclick: (e) => submitAsk(key, { parent: j.id }, e.target) }, "Ask")),
        )
      : null;
    main.replaceChildren(
      h(
        "div",
        { class: "page" },
        h("div", { class: "digest-head" }, h("h2", {}, `${fix ? "Fix" : "Question"} job #${j.id}`), jobStatus(j.status), cancel, retryButton(j)),
        stuck(j) ? h("div", { class: "warn-box" }, "Queued for more than 10 minutes. Another job is probably running (one at a time, one fix per project); see the Jobs page.") : null,
        kv([
          ["Project", j.project.name],
          ["Agent", j.agent],
          j.branch ? ["Branch", j.branch] : null,
          j.test_status ? ["Tests", TESTS[j.test_status] || j.test_status] : null,
          ["Asked by", j.requested_by.replace(/^whatsapp:/, "WhatsApp ")],
          j.chat_jid ? ["Chat", j.chat_name || j.chat_jid] : null,
          j.parent_id ? ["Follows", `#${j.parent_id}`] : null,
          ["Created", fmtTime(j.created_at)],
          ["Time", duration(j) || "—"],
        ]),
        h("h3", {}, fix ? "Task" : "Question"),
        h("p", { class: "summary" }, j.question),
        pr,
        answer,
        fix && j.status === "done" && !j.pr_url ? h("p", { class: "muted" }, "The agent changed no files, so there is no pull request.") : null,
        j.error ? h("div", { class: "error-box" }, j.error) : null,
        followUp,
        h("h3", {}, "Progress"),
        events.length
          ? h("ol", { class: "job-events" }, events.map((e) =>
              h("li", { class: `ev-${e.kind}` }, h("span", { class: "muted small" }, fmtTime(e.ts) + " "), h("span", { class: "badge" }, e.kind), " ", e.text)))
          : h("p", { class: "muted" }, active ? "Waiting for the agent…" : "No events."),
      ),
    );
  } catch (e) {
    main.replaceChildren(h("p", { class: "error pad" }, e.message));
  }
}

// ---- period recap: summarize only the last N days of a chat ---------------------------

const PERIODS = [
  [1, "Last 24 hours"],
  [3, "Last 3 days"],
  [7, "Last 7 days"],
  [30, "Last 30 days"],
];

function periodSelect(value, onchange, label) {
  return h(
    "select",
    { onchange: (e) => onchange(Number(e.target.value)), "aria-label": label },
    PERIODS.map(([d, text]) => h("option", { value: d, selected: d === value }, text)),
  );
}

// The recap of the open chat lives in state so live refreshes don't wipe it.
function recapBox(jid) {
  if (!state.recap || state.recap.jid !== jid) state.recap = { jid, days: 3, busy: false, data: null, error: null };
  const r = state.recap;
  const btn = h("button", { class: "btn", disabled: r.busy, onclick: () => runRecap(jid) }, r.busy ? "Summarizing…" : "Summarize");
  const result = r.error
    ? h("p", { class: "error small" }, r.error)
    : r.data
      ? h(
          "div",
          { class: "recap" },
          h("p", { class: "summary" }, r.data.text),
          r.data.open_items.length ? h("ul", { class: "open-items" }, r.data.open_items.map(openItem)) : null,
          h(
            "p",
            { class: "muted small" },
            `${r.data.total} message(s) since ${fmtTime(r.data.since)}` +
              (r.data.messages < r.data.total ? ` · newest ${r.data.messages} used` : "") + " · not saved ",
            h("button", { class: "link small", onclick: () => { r.data = null; loadChat(jid, { keepScroll: true }); } }, "clear"),
          ),
        )
      : null;
  return h(
    "div",
    { class: "recap-box" },
    h("h3", {}, "Summarize a period"),
    h("div", { class: "controls" }, periodSelect(r.days, (d) => { r.days = d; }, "Period"), btn),
    result,
  );
}

async function runRecap(jid) {
  const r = state.recap;
  r.busy = true;
  r.error = null;
  loadChat(jid, { keepScroll: true });
  try {
    r.data = await api("/api/chat/recap", { jid, days: r.days });
  } catch (e) {
    r.error = e.message;
  } finally {
    r.busy = false;
    if (state.route.view === "chat" && state.route.jid === jid) loadChat(jid, { keepScroll: true });
  }
}

// ---- digest: every active chat's summary on one page ----------------------------------

async function renderDigest() {
  const main = document.getElementById("main");
  const opts = state.digest || (state.digest = { project: "all", days: 1 });
  if (!state.inbox) await loadInbox();
  const projects = ((state.inbox && state.inbox.groups) || []).map((g) => g.project).filter(Boolean);
  const projectSelect = h(
    "select",
    { onchange: (e) => { opts.project = e.target.value; renderDigest(); }, "aria-label": "Project" },
    h("option", { value: "all", selected: opts.project === "all" }, "All projects"),
    projects.map((p) => h("option", { value: p.id, selected: opts.project === p.id }, p.name)),
    h("option", { value: "unassigned", selected: opts.project === "unassigned" }, "Unassigned"),
  );
  const controls = h(
    "div",
    { class: "controls" },
    projectSelect,
    periodSelect(opts.days, (d) => { opts.days = d; renderDigest(); }, "Period"),
  );
  try {
    const d = await api(`/api/digest?project=${encodeURIComponent(opts.project)}&days=${opts.days}`);
    const cards = d.chats.map((c) =>
      h(
        "article",
        { class: "digest-card" + (c.attention ? " attention" : "") },
        h(
          "div",
          { class: "digest-head" },
          h("a", { href: `#/chat/${encodeURIComponent(c.jid)}` }, (c.is_group ? "👥 " : "") + chatName(c)),
          c.project ? h("span", { class: "badge" }, c.project.name) : null,
          intentBadge(c.intent),
          h("span", { class: "muted small" }, fmtTime(c.last_message_at)),
        ),
        c.summary ? h("p", { class: "summary" }, c.summary) : h("p", { class: "muted small" }, "Not summarized yet."),
        c.open_items.length ? h("ul", { class: "open-items" }, c.open_items.map(openItem)) : null,
      ),
    );
    main.replaceChildren(
      h(
        "div",
        { class: "page" },
        h("h2", {}, "Digest"),
        controls,
        h("p", { class: "muted" }, `${d.chats.length} chat(s) active · ${d.needs} need you. Built from the saved summaries; use Re-triage in a chat to refresh one.`),
        cards.length ? cards : h("p", { class: "muted" }, "Nothing in that period."),
      ),
    );
  } catch (e) {
    main.replaceChildren(h("div", { class: "page" }, h("h2", {}, "Digest"), controls, h("p", { class: "error" }, e.message)));
  }
}

// ---- reply composer: drafts and Approve & Send ----------------------------------------

function composer(data) {
  const c = data.chat;
  const d = data.draft;
  if (state.compose.jid !== c.jid) state.compose = { jid: c.jid, text: "", dirty: false };
  const text = state.compose.dirty ? state.compose.text : d ? d.text : "";

  const area = h("textarea", {
    class: "reply-text",
    rows: "4",
    placeholder: "Write a reply, or let the AI draft one",
    "aria-label": "Reply",
    oninput: (e) => {
      state.compose.text = e.target.value;
      state.compose.dirty = true;
    },
  });
  area.value = text;
  const instruction = h("input", {
    class: "instruction",
    type: "text",
    placeholder: "Instruction for the AI (optional), e.g. say I will check tomorrow",
    "aria-label": "Instruction for the AI",
    oninput: (e) => (state.compose.instruction = e.target.value),
  });
  instruction.value = state.compose.instruction || "";
  const status = h("div", { class: "muted small compose-status" });

  const send = h("button", { class: "btn primary", onclick: () => sendReply(c, d, area, send, status) }, d ? "Approve & Send" : "Send");
  const gen = h(
    "button",
    { class: "btn", onclick: () => generateDraft(c.jid, instruction.value, gen, status) },
    d ? "Regenerate" : "Help me answer",
  );
  const discard = d ? h("button", { class: "btn", onclick: () => discardDraft(c.jid, d.id) }, "Discard") : null;

  const origin = d
    ? h(
        "div",
        { class: "muted small" },
        `AI draft · ${fmtTime(d.created_at)}`,
        d.instruction ? ` · “${d.instruction}”` : "",
        state.compose.dirty ? " · edited" : "",
      )
    : null;

  return h(
    "section",
    { class: "composer" },
    h("h3", {}, d ? "Draft reply" : "Reply"),
    origin,
    area,
    instruction,
    h("div", { class: "compose-actions" }, send, gen, discard),
    status,
  );
}

async function sendReply(c, draft, area, btn, status) {
  const text = area.value.trim();
  if (!text) return;
  // The click is the approval; the dialog guards against a stray click.
  if (!confirm(`Send this message to ${chatName(c)}?\n\n${text}`)) return;
  btn.disabled = true;
  status.textContent = "Sending…";
  try {
    await api("/api/draft/send", { jid: c.jid, text, draft_id: draft ? draft.id : null });
    state.compose = { jid: c.jid, text: "", dirty: false };
    status.textContent = "Sent.";
  } catch (e) {
    status.textContent = "";
    alert("Not sent: " + e.message);
  } finally {
    btn.disabled = false;
    await Promise.all([loadChat(c.jid), loadInbox()]);
  }
}

async function generateDraft(jid, instruction, btn, status) {
  btn.disabled = true;
  status.textContent = "Drafting…";
  try {
    await api("/api/draft/generate", { jid, instruction: instruction || null });
    state.compose = { jid, text: "", dirty: false };
  } catch (e) {
    alert("Draft failed: " + e.message);
  } finally {
    btn.disabled = false;
    status.textContent = "";
    await loadChat(jid, { keepScroll: true });
  }
}

async function discardDraft(jid, id) {
  try {
    await api("/api/draft/discard", { id });
    state.compose = { jid, text: "", dirty: false };
  } catch (e) {
    alert(e.message);
  }
  await loadChat(jid, { keepScroll: true });
}

async function setProject(jid, project) {
  try {
    await api("/api/chat/project", { jid, project: project || null });
    await Promise.all([loadChat(jid, { keepScroll: true }), loadInbox()]);
  } catch (e) {
    alert(e.message);
  }
}

async function retriage(jid, btn) {
  btn.disabled = true;
  btn.textContent = "Triaging…";
  try {
    const r = await api("/api/chat/triage", { jid });
    if (r.skipped) alert("Skipped: " + r.skipped);
  } catch (e) {
    alert("Triage failed: " + e.message);
  } finally {
    await Promise.all([loadChat(jid, { keepScroll: true }), loadInbox()]);
  }
}

// ---- settings and usage ----------------------------------------------------------------

function kv(rows) {
  return h(
    "table",
    { class: "kv" },
    rows.filter(Boolean).map(([k, v]) => h("tr", {}, h("th", {}, k), h("td", {}, v === null || v === undefined ? "—" : String(v)))),
  );
}

// ---- settings: edits are saved to pilot.toml (comments kept) and apply at once ------------

// One labelled form field. `name` is the key sent to the server; "pr.enabled" nests.
function field(label, input, hint) {
  return h("label", { class: "field" }, h("span", { class: "field-label" }, label), input, hint ? h("span", { class: "muted small" }, hint) : null);
}

function textInput(name, value, attrs = {}) {
  return h("input", { type: "text", name, value: value ?? "", ...attrs });
}

function numberInput(name, value, attrs = {}) {
  return h("input", { type: "number", name, value: value ?? "", ...attrs });
}

function checkbox(name, checked, label) {
  return h("label", { class: "check" }, h("input", { type: "checkbox", name, checked: !!checked }), " ", label);
}

function selectInput(name, options, value) {
  return h("select", { name }, options.map(([v, label]) => h("option", { value: v, selected: v === (value ?? "") }, label)));
}

// Collect a form's named inputs: checkboxes become booleans, except groups named "x[]"
// which become the list of checked values; "a.b" names nest.
function formValues(form) {
  const out = {};
  for (const el of form.querySelectorAll("[name]")) {
    let name = el.name;
    let v;
    if (name.endsWith("[]")) {
      name = name.slice(0, -2);
      out[name] = out[name] || [];
      if (el.checked) out[name].push(el.value);
      continue;
    }
    if (el.type === "checkbox") v = el.checked;
    else if (el.type === "number") v = el.value === "" ? null : Number(el.value);
    else v = el.value;
    const parts = name.split(".");
    let o = out;
    for (const p of parts.slice(0, -1)) o = o[p] = o[p] || {};
    o[parts[parts.length - 1]] = v;
  }
  return out;
}

async function saveSettings(path, body, btn) {
  const status = btn.parentElement.querySelector(".save-status");
  btn.disabled = true;
  if (status) { status.className = "save-status muted small"; status.textContent = "Saving…"; }
  try {
    await api(path, body);
    if (status) status.textContent = "Saved ✓";
    setTimeout(renderSettings, 600);
    loadInbox();
  } catch (e) {
    if (status) { status.className = "save-status error small"; status.textContent = e.message; }
    btn.disabled = false;
  }
}

function formActions(onSave, onDelete) {
  return h(
    "div",
    { class: "controls" },
    h("button", { class: "btn primary", type: "button", onclick: (e) => onSave(e.target) }, "Save"),
    onDelete ? h("button", { class: "btn", type: "button", onclick: (e) => onDelete(e.target) }, "Delete") : null,
    h("span", { class: "save-status muted small" }),
  );
}

function entryForm(entry, original, keyLabel, fields) {
  const form = h("form", { class: "settings-form", onsubmit: (e) => e.preventDefault() }, fields);
  const save = (btn) => saveSettings("/api/settings/entry", { entry, original, values: formValues(form) }, btn);
  const del = original
    ? (btn) => { if (confirm(`Delete ${entry} ${original} from pilot.toml?`)) saveSettings("/api/settings/delete", { entry, key: original }, btn); }
    : null;
  form.append(formActions(save, del));
  return form;
}

function projectForm(p, s) {
  const agents = [["", "none"], ...s.agents.map((a) => [a.id, `${a.id} (${a.kind})`])];
  const levels = [["0", "0 · store only"], ["1", "1 · summaries and tags"], ["2", "2 · + reply drafts"], ["3", "3 · + agent answers"]];
  return entryForm("project", p ? p.id : null, "id", [
    p ? null : field("Id", textInput("id", "", { placeholder: "short id, e.g. shop", required: true }), "Used by /ask <id>; cannot change later."),
    field("Name", textInput("name", p?.name)),
    field("Description", textInput("description", p?.description), "Helps the classifier and the agents."),
    field("Folder", textInput("workdir", p?.workdir, { placeholder: "C:/path/to/project" }), "A git checkout if it has an agent."),
    field("Brief file", textInput("brief", p?.brief, { placeholder: "PROJECT.md" }), "Optional context file inside the folder."),
    field("Automation", selectInput("automation", levels, String(p?.automation ?? 1))),
    field("Chats", textInput("chats", (p?.chats || []).join(", ")), "JIDs that always belong here, comma separated."),
    field("WhatsApp labels", textInput("labels", (p?.labels || []).join(", "))),
    field("Keywords", textInput("keywords", (p?.keywords || []).join(", ")), "Hints for the classifier."),
    field("Agent", selectInput("agent", agents, p?.agent || "")),
    h(
      "fieldset",
      { class: "sub" },
      h("legend", {}, "Fix jobs (pull requests)"),
      checkbox("pr.enabled", p?.pr, "Allow /fix: the agent works on a new branch and opens a PR"),
      field("Base branch", textInput("pr.base", p?.pr_base || "main")),
      field("Test command", textInput("pr.test_command", p?.test_command, { placeholder: "cargo test" }), "Run before the PR; failing tests make it a draft."),
    ),
  ]);
}

function senderForm(x, s) {
  return entryForm("sender", x ? x.jid : null, "jid", [
    x ? h("div", { class: "muted small" }, x.jid) : field("Number or JID", textInput("jid", "", { placeholder: "5511999999999" })),
    field("Name", textInput("name", x?.name)),
    h("div", { class: "checks" }, s.commands.map((c) =>
      h("label", { class: "check" }, h("input", { type: "checkbox", name: "allow[]", value: c, checked: !!x?.allow.includes(c) }), " /" + c))),
  ]);
}

function agentForm(a, s) {
  return entryForm("agent", a ? a.id : null, "id", [
    a ? null : field("Id", textInput("id", "", { placeholder: "claude" })),
    field("Kind", selectInput("kind", s.agent_kinds.map((k) => [k, k]), a?.kind || "claude")),
    field("Model", textInput("model", a?.model, { placeholder: "CLI default" })),
    field("Timeout (s)", numberInput("timeout_secs", a?.timeout_secs ?? 1800, { min: 30 })),
    field("API key variable", textInput("api_key_env", a?.api_key_env, { placeholder: "empty: use the CLI's own login" })),
    a?.command ? h("div", { class: "muted small" }, "Command: ", h("code", {}, a.command), " (edit in the file)") : null,
  ]);
}

function sectionForm(section, fields) {
  const form = h("form", { class: "settings-form", onsubmit: (e) => e.preventDefault() }, fields);
  form.append(formActions((btn) => saveSettings("/api/settings/section", { section, values: formValues(form) }, btn)));
  return form;
}

function card(title, subtitle, body, open) {
  return h("details", { class: "settings-card", open: !!open }, h("summary", {}, h("strong", {}, title), subtitle ? h("span", { class: "muted small" }, " " + subtitle) : null), body);
}

async function renderSettings() {
  const main = document.getElementById("main");
  try {
    const s = await api("/api/settings");
    const ro = !s.editable;
    main.replaceChildren(
      h(
        "div",
        { class: "page keep-focus" },
        h("h2", {}, "Settings"),
        h("p", { class: "muted" }, ro
          ? "Read-only: this pilot was not started from a config file."
          : ["Changes are saved to ", h("code", {}, s.config_path || "pilot.toml"), " (your comments are kept), checked first, and apply at once."]),
        s.config_error
          ? h("div", { class: "error-box" }, h("strong", {}, "The file on disk is invalid; the previous config is still in use:"), h("pre", {}, s.config_error))
          : null,
        h("h3", {}, "Projects"),
        s.projects.map((p) => card(p.name, `${p.id} · automation ${p.automation}${p.agent ? " · " + p.agent : ""}${p.pr ? " · PRs" : ""}`, projectForm(p, s))),
        ro ? null : card("+ Add project", "", projectForm(null, s), !s.projects.length),
        h("h3", {}, "Who may send commands"),
        h("p", { class: "muted small" }, "You (the owner) can always run every command. Everyone else is context only unless listed here."),
        s.senders.map((x) => card(x.name || x.jid, x.allow.map((c) => "/" + c).join(" "), senderForm(x, s))),
        ro ? null : card("+ Add contact", "", senderForm(null, s)),
        h("h3", {}, "Agents"),
        h("p", { class: "muted small" }, "The vendors' own CLIs, logged in by you. The pilot never reads their logins."),
        s.agents.map((a) => card(a.id, `${a.kind}${a.model ? " · " + a.model : ""}`, agentForm(a, s))),
        ro ? null : card("+ Add agent", "", agentForm(null, s)),
        h("h3", {}, "LLM (summaries, tags, drafts)"),
        card(s.llm.model, `key ${s.llm.api_key_env}: ${s.llm.key_found ? "found" : "NOT FOUND"}`, sectionForm("llm", [
          field("Model", textInput("model", s.llm.model)),
          field("Endpoint", textInput("base_url", s.llm.base_url), "OpenAI-compatible base URL."),
          field("API key variable", textInput("api_key_env", s.llm.api_key_env), "Read from the environment or .env; the key itself never goes in pilot.toml."),
          field("Reasoning effort", selectInput("reasoning_effort", [["", "default"], ["low", "low"], ["medium", "medium"], ["high", "high"]], s.llm.reasoning_effort || "")),
          field("Daily token cap", numberInput("max_daily_tokens", s.llm.max_daily_tokens, { min: 0 })),
          field("Daily USD cap", numberInput("max_daily_usd", s.llm.max_daily_usd, { min: 0, step: "0.1" }), s.llm.priced ? null : "Only applies when prices are set in the file."),
          field("Timeout (s)", numberInput("timeout_secs", s.llm.timeout_secs, { min: 5 })),
        ])),
        h("h3", {}, "Triage"),
        card(s.triage.enabled ? "On" : "Off", `debounce ${s.triage.debounce_secs}s`, sectionForm("triage", [
          checkbox("enabled", s.triage.enabled, "Summarize and tag chats automatically"),
          checkbox("include_groups", s.triage.include_groups, "Include groups"),
          checkbox("classify_unassigned", s.triage.classify_unassigned, "Ask the LLM which project an untagged chat belongs to"),
          field("Debounce (s)", numberInput("debounce_secs", s.triage.debounce_secs, { min: 0 }), "Wait for a pause in the conversation."),
          field("Confidence threshold", numberInput("confidence_threshold", s.triage.confidence_threshold, { min: 0, max: 1, step: "0.05" }), "Below it, a project is only a suggestion."),
          field("Max age (h)", numberInput("max_age_hours", s.triage.max_age_hours, { min: 1 })),
          field("Context messages", numberInput("context_messages", s.triage.context_messages, { min: 1 })),
        ])),
        h("h3", {}, "Agent jobs"),
        card(`${s.jobs.max_concurrent} at a time`, `ask ${s.jobs.ask_timeout_secs}s · fix ${s.jobs.fix_timeout_secs}s`, sectionForm("jobs", [
          field("Jobs at the same time", numberInput("max_concurrent", s.jobs.max_concurrent, { min: 1, max: 8 })),
          field("/ask time limit (s)", numberInput("ask_timeout_secs", s.jobs.ask_timeout_secs, { min: 30 })),
          field("/fix time limit (s)", numberInput("fix_timeout_secs", s.jobs.fix_timeout_secs, { min: 60 })),
          h("div", { class: "muted small" }, "Worktrees: ", h("code", {}, s.jobs.worktree_dir)),
        ])),
        h("h3", {}, "Service"),
        h("p", { class: "muted small" }, "These need a restart, so they are only edited in the file."),
        kv([
          ["Daemon", s.pilot.whatsrust_url],
          ["UI bind", s.pilot.bind],
          ["UI token", s.pilot.ui_token ? "required" : "off (loopback only)"],
          ["Database", s.pilot.db],
          ["Owner JIDs", s.pilot.owner_jids.join(", ")],
          ["History window", `${s.ingest.backfill_days} days`],
        ]),
      ),
    );
    if (ro) for (const el of main.querySelectorAll("input, select, .settings-form button")) el.disabled = true;
  } catch (e) {
    main.replaceChildren(h("p", { class: "error pad" }, e.message));
  }
}

async function renderUsage() {
  const main = document.getElementById("main");
  try {
    const u = await api("/api/usage");
    const used = u.today.prompt_tokens + u.today.completion_tokens;
    const pct = Math.min(100, (used / u.max_daily_tokens) * 100);
    main.replaceChildren(
      h(
        "div",
        { class: "page" },
        h("h2", {}, "LLM usage"),
        h("p", {}, `Today (UTC): ${used.toLocaleString()} of ${u.max_daily_tokens.toLocaleString()} tokens`,
          u.priced ? ` · $${u.today.usd.toFixed(4)} of $${u.max_daily_usd}` : ""),
        h("div", { class: "meter", role: "progressbar", "aria-valuenow": pct.toFixed(0), "aria-valuemin": "0", "aria-valuemax": "100" },
          h("div", { class: "meter-fill" + (pct >= 90 ? " hot" : ""), style: null })),
        u.priced ? null : h("p", { class: "muted small" }, "Set llm.price_in_per_mtok and price_out_per_mtok to track cost in USD."),
        h(
          "table",
          { class: "grid" },
          h("tr", {}, ["Day", "Calls", "Prompt", "Completion", "USD"].map((t) => h("th", {}, t))),
          u.days.map((d) =>
            h("tr", {}, h("td", {}, d.day), h("td", { class: "num" }, d.calls), h("td", { class: "num" }, d.prompt_tokens.toLocaleString()),
              h("td", { class: "num" }, d.completion_tokens.toLocaleString()), h("td", { class: "num" }, d.usd.toFixed(4))),
          ),
        ),
      ),
    );
    // CSP forbids inline styles in markup; set the width through the CSSOM instead.
    main.querySelector(".meter-fill").style.width = pct + "%";
  } catch (e) {
    main.replaceChildren(h("p", { class: "error pad" }, e.message));
  }
}

// ---- audit log -------------------------------------------------------------------------

const AUDIT_LABELS = { send_failed: "failed send", send: "sent", command: "command", agent: "agent job" };

function auditBadge(n) {
  const b = document.getElementById("audit-badge");
  if (!b) return;
  b.hidden = !n;
  b.textContent = n > 99 ? "99+" : String(n);
  b.title = `${n} WhatsApp message(s) the pilot could not send in the last 24 hours`;
}

function jobLink(id) {
  return h("a", { href: `#/job/${id}` }, `job #${id}`);
}

function auditDetail(e) {
  const d = e.detail || {};
  switch (e.kind) {
    case "send_failed":
      return [
        h("div", {}, h("span", { class: "error" }, d.error || "failed"), " · from ", d.origin || "?",
          d.job ? [" ", jobLink(d.job)] : null, d.command ? ` /${d.command}` : null, d.draft_id ? ` (draft #${d.draft_id})` : null),
        d.preview ? h("div", { class: "muted small" }, clipText(d.preview, 160)) : null,
      ];
    case "command":
      return `/${d.command}${d.args ? " " + clipText(d.args, 80) : ""} · ${d.status}${d.sender ? " · " + d.sender.split("@")[0] : ""}`;
    case "agent":
      return [jobLink(d.job), ` ${d.kind || "ask"} on ${d.project} with ${d.agent} · ${d.status}`,
        d.pr ? [" · ", h("a", { href: d.pr, target: "_blank", rel: "noopener noreferrer" }, "pull request")] : null];
    case "send":
      return `${d.chars} characters${d.draft_id ? ` · draft #${d.draft_id}` : ""}`;
    default:
      return h("code", { class: "small" }, JSON.stringify(d));
  }
}

async function renderAudit({ more = false } = {}) {
  const main = document.getElementById("main");
  const a = state.audit || (state.audit = { kind: "all", entries: [], kinds: [], done: false });
  try {
    const before = more && a.entries.length ? `&before=${a.entries[a.entries.length - 1].id}` : "";
    const d = await api(`/api/audit?kind=${encodeURIComponent(a.kind)}&limit=100${before}`);
    a.entries = more ? a.entries.concat(d.entries) : d.entries;
    a.kinds = d.kinds;
    a.done = d.entries.length < 100;
    const filter = h(
      "select",
      { "aria-label": "Kind", onchange: (e) => { a.kind = e.target.value; renderAudit(); } },
      h("option", { value: "all" }, "All kinds"),
      a.kinds.map((k) => h("option", { value: k.kind, selected: k.kind === a.kind }, `${AUDIT_LABELS[k.kind] || k.kind} (${k.count})`)),
    );
    const rows = a.entries.map((e) =>
      h(
        "tr",
        { class: e.kind === "send_failed" ? "row-failed" : null },
        h("td", { class: "muted small nowrap" }, fmtTime(e.ts)),
        h("td", {}, h("span", { class: `badge audit-${e.kind}` }, AUDIT_LABELS[e.kind] || e.kind)),
        h("td", {}, e.chat_jid ? h("a", { href: chatHref(e.chat_jid) }, e.chat_name || e.chat_jid.split("@")[0]) : ""),
        h("td", {}, auditDetail(e)),
      ),
    );
    main.replaceChildren(
      h(
        "div",
        { class: "page" },
        h("h2", {}, "Audit log"),
        h("p", { class: "muted" }, "What the pilot did on your behalf: commands it ran, agent jobs, messages it sent, and sends that failed."),
        h("div", { class: "controls" }, filter),
        rows.length
          ? h("table", { class: "grid" }, h("tr", {}, ["When", "Kind", "Chat", "Detail"].map((t) => h("th", {}, t))), rows)
          : h("p", { class: "muted" }, "Nothing recorded yet."),
        a.done ? null : h("button", { class: "btn", onclick: () => renderAudit({ more: true }) }, "Load older"),
      ),
    );
  } catch (e) {
    main.replaceChildren(h("p", { class: "error pad" }, e.message));
  }
}

// ---- routing and live updates ----------------------------------------------------------

function parseRoute() {
  const hash = location.hash.replace(/^#\/?/, "");
  if (hash.startsWith("chat/")) return { view: "chat", jid: decodeURIComponent(hash.slice(5)) };
  if (hash === "settings") return { view: "settings" };
  if (hash === "usage") return { view: "usage" };
  if (hash === "audit") return { view: "audit" };
  if (hash === "digest") return { view: "digest" };
  if (hash === "jobs") return { view: "jobs" };
  if (hash.startsWith("job/")) return { view: "job", id: Number(hash.slice(4)) };
  return { view: "inbox" };
}

function route() {
  state.route = parseRoute();
  document.body.dataset.view = state.route.view;
  for (const a of document.querySelectorAll("[data-nav]")) {
    const v = state.route.view;
    a.classList.toggle(
      "active",
      a.dataset.nav === v || (a.dataset.nav === "inbox" && v === "chat") || (a.dataset.nav === "jobs" && v === "job"),
    );
  }
  const main = document.getElementById("main");
  if (state.route.view === "chat") {
    main.replaceChildren(h("p", { class: "muted pad" }, "Loading…"));
    loadChat(state.route.jid);
  } else if (state.route.view === "settings") renderSettings();
  else if (state.route.view === "usage") renderUsage();
  else if (state.route.view === "audit") renderAudit();
  else if (state.route.view === "digest") renderDigest();
  else if (state.route.view === "jobs") renderJobs();
  else if (state.route.view === "job") renderJob(state.route.id);
  else main.replaceChildren(h("p", { class: "muted pad" }, "Pick a chat."));
  renderInbox();
}

let refreshTimer = null;
function onChanged() {
  clearTimeout(refreshTimer);
  refreshTimer = setTimeout(() => {
    loadInbox();
    if (state.route.view === "chat") {
      // Re-rendering would steal focus from the reply box; wait until the owner leaves it.
      if (composerFocused()) state.refreshAfterBlur = true;
      else loadChat(state.route.jid, { keepScroll: true });
    }
    if (state.route.view === "usage") renderUsage();
    if (state.route.view === "audit" && !(state.audit && state.audit.entries.length > 100)) renderAudit();
    if (state.route.view === "digest") renderDigest();
    if (state.route.view === "jobs" || state.route.view === "job") {
      if (composerFocused()) state.refreshAfterBlur = true;
      else if (state.route.view === "jobs") renderJobs();
      else renderJob(state.route.id);
    }
  }, 400);
}

function connectEvents() {
  const live = document.getElementById("live");
  const es = new EventSource("/api/events");
  es.addEventListener("open", () => live.classList.add("on"));
  es.addEventListener("error", () => live.classList.remove("on"));
  es.addEventListener("changed", onChanged);
}

function composerFocused() {
  const el = document.activeElement;
  return !!(el && el.closest && el.closest(".composer, .keep-focus"));
}

document.addEventListener("focusout", () => {
  // focusout fires before the next element gets focus; check once it has.
  setTimeout(() => {
    if (!state.refreshAfterBlur || composerFocused()) return;
    state.refreshAfterBlur = false;
    if (state.route.view === "chat") loadChat(state.route.jid, { keepScroll: true });
    else if (state.route.view === "jobs") renderJobs();
    else if (state.route.view === "job") renderJob(state.route.id);
  }, 0);
});

window.addEventListener("hashchange", route);
document.addEventListener("DOMContentLoaded", () => {
  document.getElementById("search").addEventListener("input", renderInbox);
  document.getElementById("only-attention").addEventListener("change", renderInbox);
  route();
  loadInbox();
  connectEvents();
});
