const cheetah = acquireCheetahApi();
window.addEventListener("message", (event) => {
  document.getElementById("message").textContent = JSON.stringify(event.data);
});
cheetah.postMessage("ready");
