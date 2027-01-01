const cheetah = acquireCheetahApi();
const text = document.getElementById("text");
window.addEventListener("message", (event) => {
  const message = event.data;
  if (message.path !== undefined) document.getElementById("path").textContent = message.path;
  if (message.text !== undefined && message.text !== text.value) text.value = message.text;
});
text.addEventListener("change", () => cheetah.postMessage(text.value));
cheetah.postMessage({ ready: true });
