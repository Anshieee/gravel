const composer = document.getElementById("draft-composer");
if (composer) {
    const { provider, model, prompt, runtime_mode: permissions, branch } = composer.elements;
    const modelLabel = composer.querySelector("[data-model-label]");
    const permissionLabel = document.querySelector("[data-permission-label]");
    const checkoutLabel = document.querySelector("[data-checkout-label]");
    const send = composer.querySelector(".send-button");
    const attachments = composer.querySelector("input[type=file]");
    const fullAccess = permissions.querySelector('option[value="full-access"]');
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
    for (const field of [provider, model, prompt, permissions, branch, attachments]) {
        field?.addEventListener("input", update);
        field?.addEventListener("change", update);
    }
    provider.addEventListener("change", () => {
        model.value = "";
        update();
    });
    window.addEventListener("pageshow", update);
    update();
}
