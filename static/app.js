// commun aux pages (Leads, Insight) : utilisateur connecté, curseur coloré, déconnexion
const arrowSvg = color => `<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24">`
  + `<path d="M3 2 L3 19 L8 14.5 L11.5 22 L14.5 20.6 L11 13.3 L17.5 13.3 Z" fill="${color}" stroke="#000" stroke-width="1.4" stroke-linejoin="round"/></svg>`;
function setCursor(color) {
  if (!/^#[0-9a-f]{3,8}$/i.test(color)) return; // couleur injectée dans du CSS : format strict
  document.documentElement.style.setProperty('--cursor', `url("data:image/svg+xml,${encodeURIComponent(arrowSvg(color))}") 3 2, default`);
}
// écran de chargement : affiché dès l'ouverture de la page, retiré par la page quand ses données sont là (pageReady)
const loadingEl = Object.assign(document.createElement('div'), { id: 'loading', innerHTML: '<div class="loader" role="status" aria-label="Chargement"></div>' });
document.body.appendChild(loadingEl);
const pageReady = () => { loadingEl.hidden = true; };
// résout l'utilisateur connecté (redirige vers le portail sinon)
const me = fetch('/api/auth/me').then(r => r.json()).then(({ user }) => {
  if (!user) { location.replace('/login.html'); return new Promise(() => {}); }
  document.getElementById('mename').textContent = user.name;
  document.getElementById('medot').style.background = user.color;
  setCursor(user.color);
  return user;
});
const esc = s => String(s).replace(/[&<>"]/g, ch => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[ch]));
let menuEl = null;
function closeMenu() { menuEl?.remove(); menuEl = null; }
function buildMenu(items) {
  const box = document.createElement('div');
  box.className = 'ctx';
  for (const it of items) {
    if (it === 'sep') { box.insertAdjacentHTML('beforeend', '<div class="sep"></div>'); continue; }
    if (it.info) { box.insertAdjacentHTML('beforeend', `<div class="info">${it.info}</div>`); continue; } // info : HTML déjà échappé
    const el = document.createElement('div');
    el.className = 'it' + (it.danger ? ' danger' : '');
    el.innerHTML = (it.swatch ? `<span class="sw" style="background:${it.swatch}"></span>` : '') + `<span>${esc(it.label)}</span>`
      + (it.key ? `<span class="k">${esc(it.key)}</span>` : it.sub ? '<span class="k">▸</span>' : '');
    if (it.sub) { const sub = buildMenu(it.sub); sub.classList.add('sub'); el.appendChild(sub); }
    else el.addEventListener('click', ev => { ev.stopPropagation(); closeMenu(); it.action(); });
    box.appendChild(el);
  }
  return box;
}
function openMenu(x, y, items) {
  closeMenu();
  menuEl = buildMenu(items);
  document.body.appendChild(menuEl);
  // garde le menu dans la fenêtre
  const { width, height } = menuEl.getBoundingClientRect();
  menuEl.style.left = Math.min(x, innerWidth - width - 8) + 'px';
  menuEl.style.top = Math.min(y, innerHeight - height - 8) + 'px';
  if (x + width + 220 > innerWidth) menuEl.querySelectorAll('.sub').forEach(s => s.classList.add('left'));
}
document.addEventListener('mousedown', e => { if (menuEl && !menuEl.contains(e.target)) closeMenu(); });
window.addEventListener('blur', closeMenu);
// menu profil : clic sur le nom
document.querySelector('.me').addEventListener('click', e => {
  e.stopPropagation();
  const r = e.currentTarget.getBoundingClientRect();
  openMenu(r.left + 12, r.top, [ // ramené au-dessus du bas de la fenêtre par openMenu
    { label: 'API & MCP', action: () => location.assign('/api.html') },
    'sep',
    { label: 'Se déconnecter', danger: true, action: async () => { await fetch('/api/auth/logout', { method: 'POST' }); location.replace('/login.html'); } },
  ]);
});
