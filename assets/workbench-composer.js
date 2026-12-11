const draftKey = (id) => `t3-code:draft:${id}`;
const sentDraft = document.body.dataset.sentDraft;
if (sentDraft) {
    try {
        localStorage.removeItem(draftKey(sentDraft));
    } catch {
        // The browser can disable storage.
    }
    const url = new URL(location.href);
    url.searchParams.delete("sent_draft");
    history.replaceState(null, "", url);
}

const composer = document.getElementById("draft-composer");
if (composer) {
    const { provider, model, prompt, runtime_mode: permissions, branch, draft_id: id } = composer.elements;
    const modelLabel = composer.querySelector("[data-model-label]");
    const permissionLabel = document.querySelector("[data-permission-label]");
    const checkoutLabel = document.querySelector("[data-checkout-label]");
    const send = composer.querySelector(".send-button");
    const attachments = composer.querySelector("input[type=file]");
    const fullAccess = permissions.querySelector('option[value="full-access"]');
    const fields = [provider, model, prompt, permissions, branch].filter(Boolean);
    const saveDraft = () => {
        if (!id) return;
        try {
            const state = Object.fromEntries(fields.map((field) => [field.name, field.value]));
            localStorage.setItem(draftKey(id.value), JSON.stringify(state));
        } catch {
            // The form still works if storage is unavailable or full.
        }
    };
    if (id) {
        try {
            const saved = JSON.parse(localStorage.getItem(draftKey(id.value)));
            for (const field of fields) {
                const value = saved?.[field.name];
                if (typeof value !== "string") continue;
                if (field instanceof HTMLSelectElement && !Array.from(field.options).some(
                    (option) => option.value === value && (field !== provider || !option.disabled),
                )) continue;
                field.value = value;
            }
        } catch {
            // Ignore unreadable state and open an empty composer.
        }
    }
    const update = () => {
        fullAccess.disabled = !["codex", "codex-app"].includes(provider.value);
        if (fullAccess.disabled && permissions.value === "full-access") {
            permissions.value = "approval-required";
        }
        modelLabel.textContent = model.value.trim() || provider.selectedOptions[0]?.textContent || "Select a provider";
        permissionLabel.textContent = permissions.selectedOptions[0]?.textContent || "Read only";
        if (checkoutLabel) {
            checkoutLabel.textContent = branch.value.trim() ? "New worktree" : "Current checkout";
        }
        send.disabled = !provider.value || (!prompt.value.trim() && !attachments.files.length);
    };
    const updateDraft = () => {
        update();
        saveDraft();
    };
    for (const field of [model, prompt, permissions, branch, attachments]) {
        field?.addEventListener("input", updateDraft);
        field?.addEventListener("change", updateDraft);
    }
    provider.addEventListener("change", () => {
        model.value = "";
        updateDraft();
    });
    window.addEventListener("pageshow", update);
    update();
    // Send shortcut preference (Settings → Chat), mirroring upstream's
    // composerRequiresModifier: "mod-enter" always needs Ctrl/⌘+Enter,
    // "mod-enter-multiline" only for multiline prompts, "enter" sends
    // on plain Enter. Shift+Enter always inserts a newline.
    const sendShortcutMode =
        document.cookie.match(/(?:^|;\s*)workbench_send_shortcut=([^;]*)/)?.[1] ?? "enter";
    prompt?.addEventListener("keydown", (event) => {
        if (event.isComposing || event.keyCode === 229 || event.repeat) return;
        if (event.key !== "Enter" || event.shiftKey || event.altKey) return;
        const needsModifier =
            sendShortcutMode === "mod-enter" ||
            (sendShortcutMode === "mod-enter-multiline" && /[\r\n]/.test(prompt.value));
        if (needsModifier && !event.ctrlKey && !event.metaKey) return;
        if (send.disabled) return;
        event.preventDefault();
        composer.requestSubmit();
    });
}

// Existing-thread composer: same send-shortcut preference as the draft
// composer, and Ctrl/⌘+Enter always sends.
const threadComposer = document.getElementById("composer");
if (threadComposer) {
    const prompt = threadComposer.querySelector("#prompt");
    const send = threadComposer.querySelector(".send-button");
    const followUp = threadComposer.querySelector('[name="follow_up_behavior"]');
    const sendShortcutMode =
        document.cookie.match(/(?:^|;\s*)workbench_send_shortcut=([^;]*)/)?.[1] ?? "enter";
    prompt?.addEventListener("keydown", (event) => {
        if (event.isComposing || event.keyCode === 229 || event.repeat) return;
        if (event.key !== "Enter" || event.shiftKey || event.altKey) return;
        const modifier = event.ctrlKey || event.metaKey;
        const needsModifier =
            sendShortcutMode === "mod-enter" ||
            (sendShortcutMode === "mod-enter-multiline" && /[\r\n]/.test(prompt.value));
        if (needsModifier && !modifier) return;
        if (!modifier && send?.disabled) return;
        // Follow-up behavior (Settings → Chat): holding Ctrl/⌘ at
        // submit flips queue/steer for this one message.
        if (followUp) {
            const preferred = followUp.dataset.followUpDefault || "steer";
            followUp.value = modifier ? (preferred === "steer" ? "queue" : "steer") : preferred;
        }
        event.preventDefault();
        threadComposer.requestSubmit();
    });
}

// --- Chat preferences (Settings → Chat) ---------------------------------
// Rich-text preview, skills insertion menus, and screen-reader
// announcements for the server-rendered composers.

function chatCookie(name) {
    return document.cookie.match(new RegExp(`(?:^|;\\s*)${name}=([^;]*)`))?.[1] ?? "";
}

function escapeHtml(text) {
    return text
        .replace(/&/g, "&amp;")
        .replace(/</g, "&lt;")
        .replace(/>/g, "&gt;")
        .replace(/"/g, "&quot;");
}

function inlineMarkdown(escaped) {
    return escaped
        .replace(/`([^`]+)`/g, "<code>$1</code>")
        .replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>")
        .replace(/(^|[^*])\*([^*\n]+)\*/g, "$1<em>$2</em>")
        .replace(/\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)/g, '<a href="$2">$1</a>');
}

// Minimal formatted preview while typing (upstream's rich-text
// composer formats inline; the submitted prompt stays plain text).
function renderRichPreview(text) {
    const blocks = [];
    let paragraph = [];
    let list = null;
    const flushParagraph = () => {
        if (paragraph.length) {
            blocks.push(`<p>${inlineMarkdown(escapeHtml(paragraph.join(" ")))}</p>`);
            paragraph = [];
        }
    };
    const flushList = () => {
        if (list) {
            blocks.push(`<ul>${list.map((item) => `<li>${inlineMarkdown(escapeHtml(item))}</li>`).join("")}</ul>`);
            list = null;
        }
    };
    for (const line of text.split("\n")) {
        const heading = line.match(/^(#{1,6})\s+(.*)$/);
        const item = line.match(/^\s*[-*]\s+(.*)$/);
        if (!line.trim()) {
            flushParagraph();
            flushList();
        } else if (heading) {
            flushParagraph();
            flushList();
            blocks.push(`<h${heading[1].length}>${inlineMarkdown(escapeHtml(heading[2]))}</h${heading[1].length}>`);
        } else if (item) {
            flushParagraph();
            (list = list || []).push(item[1]);
        } else if (line.startsWith("> ")) {
            flushParagraph();
            flushList();
            blocks.push(`<blockquote>${inlineMarkdown(escapeHtml(line.slice(2)))}</blockquote>`);
        } else {
            flushList();
            paragraph.push(line.trim());
        }
    }
    flushParagraph();
    flushList();
    return blocks.join("");
}

let skillsCache = null;
function loadSkills() {
    if (!skillsCache) {
        skillsCache = fetch("/api/v1/skills", { credentials: "same-origin" })
            .then((response) => (response.ok ? response.json() : []))
            .then((skills) => (Array.isArray(skills) ? skills : []))
            .catch(() => []);
    }
    return skillsCache;
}

function attachChatEnhancements(textarea) {
    if (!textarea || textarea.dataset.chatEnhanced) return;
    textarea.dataset.chatEnhanced = "1";
    const form = textarea.closest("form");

    if (chatCookie("workbench_composer_rich_text") !== "0") {
        const preview = document.createElement("div");
        preview.className = "composer-rich-preview";
        preview.setAttribute("aria-hidden", "true");
        textarea.after(preview);
        const updatePreview = () => {
            preview.innerHTML = textarea.value.trim() ? renderRichPreview(textarea.value) : "";
            preview.hidden = !textarea.value.trim();
        };
        textarea.addEventListener("input", updatePreview);
        updatePreview();
    }

    // Skill insertion menus: `$name` always, `/name` only when the
    // slash-menu preference is on (Settings → Chat).
    const menu = document.createElement("div");
    menu.className = "composer-skill-menu";
    menu.hidden = true;
    textarea.after(menu);
    let menuTrigger = null;
    let menuItems = [];
    const closeMenu = () => {
        menu.hidden = true;
        menuTrigger = null;
        menuItems = [];
    };
    const insertSkill = (item) => {
        const value = textarea.value;
        const caret = textarea.selectionStart ?? value.length;
        const start = caret - menuTrigger.length;
        textarea.value = `${value.slice(0, start)}${menuTrigger[0]}${item.name} ${value.slice(caret)}`;
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
        textarea.focus();
        textarea.setSelectionRange(start + item.name.length + 2, start + item.name.length + 2);
        closeMenu();
    };
    menu.addEventListener("mousedown", (event) => {
        const button = event.target.closest("[data-skill-index]");
        if (!button) return;
        event.preventDefault();
        const item = menuItems[Number(button.dataset.skillIndex)];
        if (item) insertSkill(item);
    });
    textarea.addEventListener("keydown", (event) => {
        if (menu.hidden || !menuTrigger) return;
        if (event.key === "Enter" || event.key === "Tab") {
            const item = menuItems[0];
            if (item) {
                event.preventDefault();
                event.stopImmediatePropagation();
                insertSkill(item);
            }
        } else if (event.key === "Escape") {
            closeMenu();
        }
    }, true);
    textarea.addEventListener("input", async () => {
        const caret = textarea.selectionStart ?? textarea.value.length;
        const before = textarea.value.slice(0, caret);
        const match = before.match(/(?:^|\s)([$/])([\w-]*)$/);
        if (!match) {
            closeMenu();
            return;
        }
        const [, sigil, query] = match;
        if (sigil === "/" && chatCookie("workbench_skills_slash") === "0") {
            closeMenu();
            return;
        }
        const skills = await loadSkills();
        if (textarea.value.slice(0, textarea.selectionStart ?? 0) !== before) return;
        const needle = query.toLowerCase();
        menuItems = skills
            .filter((skill) => skill.enabled !== false && skill.name?.toLowerCase().includes(needle))
            .slice(0, 8);
        menuTrigger = `${sigil}${query}`;
        if (!menuItems.length) {
            closeMenu();
            return;
        }
        menu.innerHTML = menuItems
            .map((skill, index) => `<button type="button" data-skill-index="${index}"><strong>${escapeHtml(skill.name)}</strong>${skill.description ? ` — ${escapeHtml(skill.description)}` : ""}</button>`)
            .join("");
        menu.hidden = false;
    });
    textarea.addEventListener("blur", () => setTimeout(closeMenu, 150));
    if (form) form.addEventListener("submit", closeMenu);
}

attachChatEnhancements(document.getElementById("draft-prompt") || document.querySelector("#draft-composer textarea[name='prompt']"));
attachChatEnhancements(document.querySelector("#composer #prompt"));

// Screen-reader announcements (Settings → Chat): the live region is
// server-rendered with the current text; poll the thread snapshot
// and re-announce on change at the configured level.
function srStatusLabel(status) {
    const token = String(status || "").toLowerCase();
    if (token.includes("approval")) return "Needs approval";
    if (token === "queued" || token === "pending") return "Queued";
    if (token.includes("fail") || token.includes("error")) return "Failed";
    if (token.includes("interrupt")) return "Interrupted";
    if (/running|active|streaming|working|busy|generating|in-progress|inprogress|processing|started|live/.test(token)) return "Working";
    if (token === "idle" || token === "completed" || token === "done") return "Done";
    return "";
}

function srAnnouncementText(snapshot, mode) {
    const thread = snapshot?.thread ?? {};
    const label = srStatusLabel(thread.status);
    const title = thread.title || "";
    const statusText = label ? `${label}: ${title}` : title;
    const snippet = (text) => String(text || "").split(/\s+/).filter(Boolean).join(" ").slice(0, 160);
    const messages = Array.isArray(snapshot?.messages) ? snapshot.messages : [];
    if (mode === "messages") {
        const latest = [...messages].reverse().find((message) => message.role === "assistant");
        return latest ? `${statusText}. ${snippet(latest.text)}` : statusText;
    }
    if (mode === "everything") {
        const latest = messages[messages.length - 1];
        return latest ? `${statusText}. ${snippet(latest.text)}` : statusText;
    }
    return statusText;
}

const srRegion = document.querySelector("[data-sr-announcements]");
if (srRegion) {
    const threadId = srRegion.dataset.threadId;
    const mode = srRegion.dataset.srAnnouncements || "status";
    let lastText = srRegion.textContent;
    const refresh = async () => {
        if (document.visibilityState !== "visible") return;
        try {
            const response = await fetch(`/api/v1/threads/${threadId}`, { credentials: "same-origin" });
            if (!response.ok) return;
            const text = srAnnouncementText(await response.json(), mode);
            if (text && text !== lastText) {
                lastText = text;
                srRegion.textContent = text;
            }
        } catch {
            /* keep the last announcement; polling resumes */
        }
    };
    window.WorkbenchAnnouncements = { refresh, textFor: srAnnouncementText };
    setInterval(refresh, 5000);
}
