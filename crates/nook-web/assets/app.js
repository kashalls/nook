// Keeps the page current without losing where the reader is.
const every = 5000;
const main = () => document.querySelector("main");

async function refresh() {
  if (document.hidden || !main().hasAttribute("data-live")) return;
  let text;
  try {
    const answer = await fetch(location.href, { credentials: "same-origin" });
    if (answer.status === 401) return location.reload();
    text = await answer.text();
  } catch {
    document.body.classList.add("stale");
    return;
  }
  const next = new DOMParser().parseFromString(text, "text/html").querySelector("main");
  if (!next) return;
  document.body.classList.remove("stale");
  if (next.innerHTML !== main().innerHTML && !String(getSelection())) main().replaceWith(next);
}

setInterval(refresh, every);
document.addEventListener("visibilitychange", refresh);
