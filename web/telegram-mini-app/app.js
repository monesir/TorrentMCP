const telegram = window.Telegram?.WebApp;
const form = document.querySelector("#search");
const results = document.querySelector("#results");
const status = document.querySelector("#status");
const submit = document.querySelector("#search-button");
const confirm = document.querySelector("#confirm");
const pending = new Map();
const labels = {
 cached: "متوفر في كاش TorBox", not_cached: "غير مخزّن في TorBox",
 unknown: "الكاش غير متحقق", not_checkable: "الكاش غير قابل للتحقق",
 submitted: "أُرسل للمحمّل", completed: "اكتمل التنزيل", failed: "تعذّر بدء التنزيل",
 waiting_provider: "بانتظار TorBox", needs_selection: "النسخة تحتاج اختيار ملفات",
 provider_ready: "الملفات جاهزة في TorBox", cache_miss: "النسخة الآن خارج الكاش",
 submission_unknown: "تعذّر تأكيد الإرسال. تحقّق من جهازك قبل إعادة الطلب.",
 cancelled: "أُلغي الطلب",
};
const terminal = new Set(["completed", "failed", "cache_miss", "cancelled", "submission_unknown", "needs_selection"]);
telegram?.ready();
telegram?.expand();

async function api(path, data) {
 if (!telegram?.initData) throw new Error("افتح التطبيق من زر البوت داخل تيليجرام.");
 const response = await fetch(path, {
  method: data ? "POST" : "GET",
  headers: {"Content-Type":"application/json", "X-Telegram-Init-Data":telegram.initData},
  body: data ? JSON.stringify(data) : undefined,
 });
 if (response.status === 401) throw new Error("أعد فتح التطبيق من حساب تيليجرام المرتبط بالبوت.");
 if (response.status === 409) throw new Error("أكّد السماح بتجهيز النسخة على TorBox أولًا.");
 if (response.status === 429) throw new Error("فيه طلب قيد التنفيذ. جرّب بعد ما ينتهي.");
 if (response.status === 404) throw new Error("انتهت صلاحية الإصدار المختار. ابحث عنه مرة ثانية.");
 if (!response.ok) throw new Error("تعذّر الاتصال بـTorrentX. تحقّق أن جهاز الـPC شغّال.");
 return response.json();
}

function element(tag, text, className) {
 const node = document.createElement(tag);
 node.textContent = text;
 if (className) node.className = className;
 return node;
}

const displayValue = value => Array.isArray(value) ? value.filter(x => ["number","string"].includes(typeof x)).join(" / ")
 : ["number","string"].includes(typeof value) ? String(value) : "";

function release(item) {
 const card = element("li", "");
 card.dataset.cache = item.cache;
 const title = element("h2", item.title, "release-title");
 title.dir = "auto";
 card.append(title);
 const values = Object.fromEntries(Object.entries(item.specs).map(([key,value]) => [key, displayValue(value)]));
 const resolution = values.resolution ? values.resolution + "p" : "";
 const specs = [resolution, values.release_source, values.source_format, values.video_codec].filter(Boolean);
 if (specs.length) {
  const facts = element("p", specs.join(" · "), "specs");
  facts.dir = "ltr";
  card.append(facts);
 }
 const meta = element("div", "", "meta");
 meta.append(element("span", labels[item.cache] || labels.unknown, "cache"));
 if (Number.isFinite(item.size_bytes)) {
  const size = element("bdi", (item.size_bytes / 1e9).toFixed(2) + " GB", "size");
  size.dir = "ltr";
  meta.append(size);
 }
 if (Number.isInteger(item.seeders) && (item.cache !== "cached" || item.seeders >= 10)) {
  meta.append(element("span", "سيدرز " + item.seeders, "specs"));
 }
 card.append(meta);
 const button = element("button", "اختر للتنزيل", "release-action");
 const receipt = element("span", "", "receipt");
 receipt.setAttribute("aria-live", "polite");
 button.addEventListener("click", () => {
  confirm.returnValue = "";
  document.querySelector("#chosen").textContent = item.title;
  confirm.showModal();
  confirm.onclose = () => {
   if (confirm.returnValue === "download") download(item, button, receipt);
  };
 });
 card.append(button, " ", receipt);
 return card;
}

async function download(item, button, receipt) {
 button.disabled = true;
 receipt.textContent = "جارٍ إرسال الطلب…";
 try {
  const response = await api("/api/download", {id:item.id, allow_provider_download:item.cache !== "cached"});
  renderReceipt(response, item, button, receipt);
 } catch (error) {
  receipt.textContent = error.message;
  button.disabled = false;
 }
}

function renderReceipt(response, item, button, receipt) {
 receipt.textContent = labels[response.state] || labels.submission_unknown;
 if (response.state === "cache_miss") {
  item.cache = "not_cached";
  button.closest("li").dataset.cache = "not_cached";
  button.closest("li").querySelector(".cache").textContent = labels.not_cached;
  button.disabled = false;
 }
 const attempt = pending.get(item.id) || 0;
 if (!terminal.has(response.state) && response.job_id && attempt < 30) {
  pending.set(item.id, attempt + 1);
  setTimeout(async () => {
   if (!receipt.isConnected) return;
   try {
    renderReceipt(await api("/api/download/" + item.id), item, button, receipt);
   } catch {
    receipt.textContent += " · التحديث غير متاح";
   }
  }, 5000);
 } else {
  pending.delete(item.id);
 }
}

form.addEventListener("submit", async event => {
 event.preventDefault();
 results.replaceChildren();
 submit.disabled = true;
 status.textContent = "جارٍ البحث وفحص الكاش…";
 const data = Object.fromEntries(new FormData(form));
 try {
  const report = await api("/api/search", data);
  results.replaceChildren(...report.releases.map(release));
  status.textContent = report.releases.length
   ? String(report.releases.length) + " إصدار" + (report.partial ? " · بعض المصادر لم تستجب" : "")
   : report.failed ? "مصادر البحث لم تستجب. جرّب مرة ثانية." : "ما حصلنا إصدارات للاسم هذا.";
 } catch (error) {
  status.textContent = error.message;
 } finally {
  submit.disabled = false;
 }
});
