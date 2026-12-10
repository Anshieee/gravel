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
        event.preventDefault();
        threadComposer.requestSubmit();
    });
}
