"use strict";

function bindAudioToggle(id, tr, onChange) {
  const button = document.getElementById(id);
  const key = `gomoku.${id}`;
  let enabled = localStorage.getItem(key) !== "off";

  function apply() {
    button.setAttribute("aria-pressed", String(enabled));
    button.textContent = enabled ? tr("开", "On") : tr("关", "Off");
    onChange(enabled);
  }

  button.addEventListener("click", () => {
    enabled = !enabled;
    localStorage.setItem(key, enabled ? "on" : "off");
    apply();
  });
  apply();
}
