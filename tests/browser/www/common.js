// What all pages of the bench have in common: times between pictures, long tasks, and a word back to the host.
const q = new URLSearchParams(location.search);
const say = (what, o) => fetch("/report", { method: "POST", body: JSON.stringify({ what, tag: q.get("tag") || "", ...o }) });
const stat = v => { const s = [...v].sort((a, b) => a - b), at = p => +(s[Math.min(s.length - 1, Math.floor(s.length * p))] ?? 0).toFixed(1); return { n: s.length, mid: at(.5), p95: at(.95), p99: at(.99), max: at(1), mean: +(s.reduce((a, b) => a + b, 0) / (s.length || 1)).toFixed(2) }; };
// Calls `each(t)` for every picture during `secs` seconds; gives back how they came.
const frames = (secs, each = () => {}) => new Promise(done => {
  const dt = []; let last = 0, first = 0;
  const go = t => { if (last) dt.push(t - last); else first = t; last = t; if (t - first > secs * 1000) { done({ fps: +(dt.length * 1000 / (last - first)).toFixed(1), late: dt.filter(d => d > 25).length, ...stat(dt) }); return; } each(t - first); requestAnimationFrame(go); };
  requestAnimationFrame(go);
});
// How late a timer of 4 ms comes: what else keeps the page's thread.
const busy = () => { let on = true, last = performance.now(); const v = []; const go = () => { const t = performance.now(); v.push(t - last - 4); last = t; if (on) setTimeout(go, 4); }; setTimeout(go, 4); return () => { on = false; return { over50: v.filter(x => x > 50).length, worst: +Math.max(0, ...v).toFixed(1) }; }; };
const wait = ms => new Promise(r => setTimeout(r, ms));
// The same words every time.
const rand = (s => () => (s = (s * 1103515245 + 12345) & 0x7fffffff) / 0x7fffffff)(7);
const W = "la ricerca nel web di una parola che non si trova mai dove dovrebbe essere quando serve davvero astronomy kernel compositor window network packet travel recipe weather football mountains recensione prezzo guida ufficiale storia immagini mappe traduzione notizie".split(" ");
const word = () => W[Math.floor(rand() * W.length)], words = n => Array.from({ length: n }, word).join(" ");
