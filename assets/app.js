(() => {
  const q = document.querySelector('input[type="search"]');
  const items = Array.from(document.querySelectorAll('.hit, .img-card'));
  const tabs = Array.from(document.querySelectorAll('.tabs button'));
  let idx = -1;

  function isEditable(el) {
    return !!el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT' || el.isContentEditable);
  }

  function select(next) {
    if (!items.length) return;
    if (idx >= 0 && items[idx]) items[idx].classList.remove('kb-sel');
    idx = Math.max(0, Math.min(items.length - 1, next));
    const el = items[idx];
    el.classList.add('kb-sel');
    el.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
  }

  function clearSelection() {
    if (idx >= 0 && items[idx]) items[idx].classList.remove('kb-sel');
    idx = -1;
  }

  function activeLink(newTab) {
    if (idx < 0 || !items[idx]) return;
    const el = items[idx];
    const a = el.matches('a') ? el : el.querySelector('h3 a');
    if (!a || !a.href) return;
    if (newTab) {
      window.open(a.href, '_blank', 'noopener,noreferrer');
    } else {
      window.location.href = a.href;
    }
  }

  document.addEventListener('keydown', (e) => {
    if (e.metaKey || e.ctrlKey || e.altKey) return;
    const active = document.activeElement;

    if (e.key === 'Escape') {
      if (isEditable(active)) {
        active.blur();
        e.preventDefault();
      } else if (idx >= 0) {
        clearSelection();
        e.preventDefault();
      }
      return;
    }

    if (isEditable(active)) return;

    if (e.key === '/') {
      if (q) {
        e.preventDefault();
        q.focus();
        q.select();
        window.scrollTo({ top: 0, behavior: 'smooth' });
      }
      return;
    }

    if (e.key === 'j' || e.key === 'ArrowDown') {
      if (items.length) {
        e.preventDefault();
        select(idx < 0 ? 0 : idx + 1);
      }
      return;
    }

    if (e.key === 'k' || e.key === 'ArrowUp') {
      if (items.length && idx >= 0) {
        e.preventDefault();
        if (idx === 0) {
          clearSelection();
          window.scrollTo({ top: 0, behavior: 'smooth' });
        } else {
          select(idx - 1);
        }
      }
      return;
    }

    if (e.key === 'Enter' && idx >= 0) {
      e.preventDefault();
      activeLink(e.shiftKey);
      return;
    }

    if (e.key === 'o' && idx >= 0) {
      e.preventDefault();
      activeLink(true);
      return;
    }

    if (e.key === 'r' && idx >= 0) {
      const reader = items[idx].querySelector('a.pill');
      if (reader && reader.href) {
        e.preventDefault();
        window.location.href = reader.href;
      }
      return;
    }

    if (e.key === '[' || e.key === 'h') {
      const prev = document.querySelector('.pager button[data-nav="prev"]');
      if (prev) { e.preventDefault(); prev.click(); }
      return;
    }

    if (e.key === ']' || e.key === 'l') {
      const next = document.querySelector('.pager button[data-nav="next"]');
      if (next) { e.preventDefault(); next.click(); }
      return;
    }

    if (e.key >= '1' && e.key <= '6') {
      const tab = tabs[Number(e.key) - 1];
      if (tab) { e.preventDefault(); tab.click(); }
    }
  });
})();
