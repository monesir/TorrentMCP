const catalogPanel = document.querySelector("#catalog-panel");
const catalogButton = document.querySelector("#show-catalog");
const catalogForm = document.querySelector("#catalog-search");
const catalogStatus = document.querySelector("#catalog-status");
const catalogGrid = document.querySelector("#catalog-grid");
const catalogDetail = document.querySelector("#catalog-detail");
const catalogPages = document.querySelector("#catalog-pages");
const catalogPrevious = document.querySelector("#catalog-prev");
const catalogNext = document.querySelector("#catalog-next");
const catalogPageSize = 500;
let catalogRevision = 0;
let genreRevision = 0;
let catalogPage = 1;
let catalogFilters;

function catalogAction(text, callback) {
 const node = element("button", text);
 node.type = "button";
 node.addEventListener("click", callback);
 return node;
}

function catalogPoster(item) {
 if (!item.poster) return element("span", "بدون ملصق", "catalog-placeholder");
 const image = element("img");
 image.src = item.poster;
 image.alt = "";
 image.loading = "lazy";
 image.addEventListener("error", () => image.replaceWith(element("span", "بدون ملصق", "catalog-placeholder")));
 return image;
}

function catalogListView() {
 catalogDetail.hidden = true;
 catalogGrid.hidden = false;
 catalogForm.hidden = false;
 catalogPages.hidden = catalogNext.disabled && catalogPrevious.disabled;
}

function catalogChoose(item, season, episode) {
 showDownloads(false);
 const query = form.elements.query;
 const name = item.original_title || item.title;
 const code = number => String(number).padStart(2, "0");
 const suffix = episode ? " S" + code(season.number) + "E" + code(episode.number) : (item.year ? " " + item.year : "");
 query.value = name.slice(0, query.maxLength - suffix.length) + suffix;
 form.elements.category.value = item.kind === "movie" ? "movies" : "tv";
 results.replaceChildren();
 if (submit.disabled) {
  status.textContent = "اختر جهاز تنزيل متصلًا ثم ابدأ البحث عن الإصدارات.";
  query.focus();
 } else {
  form.requestSubmit();
 }
}

async function loadCatalogGenres() {
 const select = catalogForm.elements.genre;
 const revision = ++genreRevision;
 select.replaceChildren(new Option("الكل", ""));
 try {
  const report = await request("/api/catalog/" + catalogForm.elements.kind.value + "/genres");
  if (revision === genreRevision) {
   select.append(...report.genres.map(genre => new Option(genre.name, genre.id)));
  }
 } catch {
  // Browsing and title search can still be used.
 }
}

async function loadCatalog(page) {
 const revision = ++catalogRevision;
 const {kind, q, year, genre} = catalogFilters;
 const params = new URLSearchParams({page});
 if (q) params.set("q", q);
 if (year) params.set("year", year);
 if (genre && !q) params.set("genre", genre);
 catalogListView();
 catalogPages.hidden = true;
 catalogGrid.replaceChildren();
 catalogStatus.textContent = "جارٍ تحميل المكتبة…";
 try {
  const report = await request("/api/catalog/" + kind + "?" + params);
  if (revision !== catalogRevision) return;
  catalogGrid.replaceChildren(...report.items.map(item => {
   const card = catalogAction("", () => openCatalogTitle(item));
   card.className = "catalog-card";
   const title = element("strong", item.title);
   title.dir = "auto";
   card.append(catalogPoster(item), title, element("span", item.year, "specs"));
   return card;
  }));
  catalogPage = report.page;
  catalogPrevious.disabled = catalogPage === 1;
  catalogNext.disabled = catalogPage >= Math.min(catalogPageSize, report.pages);
  catalogPages.hidden = catalogPrevious.disabled && catalogNext.disabled;
  catalogStatus.textContent = report.items.length ? "" : "ما حصلنا أعمالًا تطابق البحث.";
 } catch {
  if (revision === catalogRevision) catalogStatus.textContent = "تعذّر تحميل المكتبة. اضغط «عرض» للمحاولة مرة ثانية.";
 }
}

async function openCatalogTitle(item) {
 const revision = ++catalogRevision;
 catalogGrid.hidden = true;
 catalogForm.hidden = true;
 catalogPages.hidden = true;
 catalogDetail.hidden = false;
 catalogDetail.replaceChildren(catalogAction("رجوع إلى المكتبة", () => {
  ++catalogRevision;
  catalogStatus.textContent = "";
  catalogListView();
 }));
 catalogStatus.textContent = "جارٍ تحميل تفاصيل العمل…";
 try {
  const data = await request("/api/catalog/" + item.kind + "/" + item.id);
  if (revision !== catalogRevision) return;
  const name = element("h2", data.title);
  name.dir = "auto";
  catalogDetail.append(name, element("p", [data.year, ...data.genres].filter(Boolean).join(" · "), "specs"));
  if (data.original_title !== data.title) {
   const original = element("p", data.original_title, "specs");
   original.dir = "auto";
   catalogDetail.append(original);
  }
  if (data.overview) catalogDetail.append(element("p", data.overview));
  if (data.kind === "movie") {
   catalogDetail.append(catalogAction("ابحث عن الإصدارات", () => catalogChoose(data)));
  } else if (data.seasons.length) {
   showCatalogSeasons(data);
  } else {
   catalogDetail.append(element("p", "تفاصيل المواسم غير متوفرة."));
  }
  catalogStatus.textContent = "";
 } catch {
  if (revision === catalogRevision) catalogStatus.textContent = "تعذّر تحميل التفاصيل. ارجع إلى المكتبة وحاول مجددًا.";
 }
}

function showCatalogSeasons(data) {
 const seasonPicker = element("select");
 seasonPicker.setAttribute("aria-label", "الموسم");
 seasonPicker.append(new Option("اختر الموسم", ""),
  ...data.seasons.map(season => new Option(season.name || "الموسم " + season.number, season.number)));
 const episodes = element("div", "", "catalog-episodes");
 let seasonRevision = 0;
 seasonPicker.addEventListener("change", async () => {
  const revision = ++seasonRevision;
  episodes.replaceChildren();
  if (seasonPicker.value === "") return;
  const season = data.seasons.find(entry => entry.number === Number(seasonPicker.value));
  episodes.textContent = "جارٍ تحميل الحلقات…";
  try {
   const report = await request("/api/catalog/tv/" + data.id + "/season/" + season.number);
   if (revision !== seasonRevision) return;
   episodes.replaceChildren(...report.episodes.map(episode => catalogAction(
    episode.number + " · " + episode.name, () => catalogChoose(data, season, episode))));
   if (!report.episodes.length) episodes.textContent = "لا توجد حلقات لهذا الموسم.";
  } catch {
   if (revision === seasonRevision) episodes.textContent = "تعذّر تحميل الحلقات. أعد اختيار الموسم.";
  }
 });
 catalogDetail.append(seasonPicker, episodes);
}

catalogForm.addEventListener("submit", event => {
 event.preventDefault();
 catalogFilters = Object.fromEntries(new FormData(catalogForm));
 loadCatalog(1);
});
catalogForm.elements.kind.addEventListener("change", () => {
 loadCatalogGenres();
 catalogForm.requestSubmit();
});
catalogForm.elements.q.addEventListener("input", () => {
 catalogForm.elements.genre.disabled = Boolean(catalogForm.elements.q.value.trim());
});
catalogPrevious.addEventListener("click", () => loadCatalog(catalogPage - 1));
catalogNext.addEventListener("click", () => loadCatalog(catalogPage + 1));
catalogButton.addEventListener("click", () => {
 searchPanel.hidden = downloadsPanel.hidden = true;
 catalogPanel.hidden = false;
 for (const button of document.querySelectorAll(".app-views button")) {
  button.setAttribute("aria-pressed", String(button === catalogButton));
 }
 document.querySelector("#screen-title").textContent = "المكتبة";
 if (!catalogFilters) {
  loadCatalogGenres();
  catalogForm.requestSubmit();
 }
});
if (telegram?.initData) {
 request("/api/catalog").then(result => { catalogButton.hidden = !result.enabled; }).catch(() => {});
}
