(() => {
  const selectors = 'a,button,input,textarea,select,[role=button],[role=link],[role=checkbox],[role=searchbox],[role=textbox],h1,h2';
  const skipped = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'HEAD', 'IFRAME', 'FRAME', 'OBJECT', 'EMBED']);
  const blocks = /^(block|flow-root|flex|grid|list-item|table|table-row|table-caption)$/;
  const refs = new Map();
  function parent(element) {
    return element.parentElement || element.getRootNode().host || null;
  }
  function displayed(el) {
    for (let node = el; node; node = parent(node)) {
      const style = getComputedStyle(node);
      if (style.display === 'none' || style.contentVisibility === 'hidden' || Number(style.opacity) === 0) return false;
    }
    return true;
  }
  function visible(el) {
    return displayed(el) && getComputedStyle(el).visibility === 'visible'
      && [...el.getClientRects()].some(r => r.width > 0 && r.height > 0);
  }
  function protectedField(el) {
    const field = el.control || el;
    const auto = (field.getAttribute('autocomplete') || '').toLowerCase();
    const label = [field.type, field.name, field.id, field.getAttribute('aria-label'),
      field.labels?.[0]?.innerText, field.getAttribute('placeholder')].join(' ').toLowerCase();
    return field.type === 'password' || /password|one-time-code|\bcc-/.test(auto)
      || /\b(otp|cvv|cvc|password|passcode)\b|credit.?card|card.?number|verification.?code|security.?code/.test(label);
  }
  function captcha() {
    return !!document.querySelector('.g-recaptcha,.h-captcha,iframe[src*=recaptcha],iframe[src*=hcaptcha]');
  }
  function check() {
    if (captcha()) throw new Error("A CAPTCHA requires the user's response in the browser.");
  }
  function checkField(el) {
    if (protectedField(el)) throw new Error('Password, one-time-code, and payment fields require the user.');
  }
  function ref(id) {
    const el = refs.get(id);
    if (!el?.isConnected || el.ownerDocument !== document || !visible(el))
      throw new Error('Take a new browser_snapshot; the ref is expired, hidden, or unknown.');
    return el;
  }
  function read(node) {
    if (node.nodeType === Node.TEXT_NODE) {
      const style = getComputedStyle(node.parentElement);
      if (style.visibility !== 'visible') return '';
      return style.whiteSpace.startsWith('pre') || style.whiteSpace === 'break-spaces'
        ? node.nodeValue : node.nodeValue.replace(/\s+/g, ' ');
    }
    if (node.nodeType !== Node.ELEMENT_NODE || skipped.has(node.tagName)) return '';
    if (node.matches('input,textarea,[contenteditable]') && protectedField(node)) return '';
    const style = getComputedStyle(node);
    if (style.display === 'none' || style.contentVisibility === 'hidden' || Number(style.opacity) === 0) return '';
    if (node.tagName === 'BR') return '\n';
    const text = Array.from(node.childNodes, read).join('');
    if (style.display === 'table-cell') return text + '\t';
    return blocks.test(style.display) ? '\n' + text + '\n' : text;
  }
  function active() {
    check();
    let el = document.activeElement;
    while (el?.shadowRoot?.activeElement) el = el.shadowRoot.activeElement;
    if (!el?.isConnected || el.ownerDocument !== document)
      throw new Error('The focused browser element could not be verified.');
    checkField(el);
    if (!visible(el)) throw new Error('The focused browser element is hidden.');
    return el;
  }
  return globalThis.axonBrowser = {
    ready: () => document.readyState !== 'loading',
    info: () => ({Url: location.href, Title: document.title}),
    active,
    matchesFocus: id => active() === ref(id),
    scroll: direction => { check(); window.scrollBy(0, direction * innerHeight); },
    scan: text => {
      check();
      refs.clear();
      const Elements = [];
      for (const el of document.querySelectorAll(selectors)) {
        if (!visible(el)) continue;
        const Name = (el.getAttribute('aria-label') || el.labels?.[0]?.innerText || read(el)
          || el.getAttribute('placeholder') || el.getAttribute('title') || '').trim().slice(0, 160);
        if (text !== null && !Name.toLowerCase().includes(text.toLowerCase())) continue;
        let Ref;
        do { Ref = crypto.getRandomValues(new Uint32Array(1))[0].toString(16).padStart(8, '0'); } while (refs.has(Ref));
        refs.set(Ref, el);
        Elements.push({Ref, Name, Role: el.getAttribute('role') || el.tagName.toLowerCase()});
        if (Elements.length >= 40) break;
      }
      return {Url: location.href, Title: document.title, Elements};
    },
    text: id => {
      check();
      const node = id === null ? document.body : ref(id);
      return node ? read(node).replace(/\n{3,}/g, '\n\n').trim() : '';
    },
    clickPoint: id => {
      check();
      const el = ref(id);
      checkField(el);
      if (el.disabled) throw new Error('The selected browser element is disabled.');
      el.scrollIntoView({ block:'center', inline:'center', behavior:'instant' });
      for (const rect of el.getClientRects()) {
        const left = Math.max(0, rect.left), right = Math.min(innerWidth, rect.right);
        const top = Math.max(0, rect.top), bottom = Math.min(innerHeight, rect.bottom);
        if (left >= right || top >= bottom) continue;
        const x = (left + right) / 2, y = (top + bottom) / 2;
        const hit = document.elementFromPoint(x, y);
        if (hit && el.contains(hit) && !['IFRAME','FRAME','OBJECT','EMBED'].includes(hit.tagName)) {
          checkField(hit);
          return {x, y};
        }
      }
      throw new Error('The selected browser element is covered or outside the viewport.');
    },
    fill: (id, text, submit) => {
      check();
      const el = ref(id);
      checkField(el);
      const prototype = el instanceof HTMLInputElement ? HTMLInputElement.prototype
        : el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : null;
      if (!prototype || el.disabled || el.readOnly || !/^(text|search|url|tel|email|number|date|time|month|week|datetime-local|textarea)$/.test(el.type))
        throw new Error('Choose an editable browser text field.');
      Object.getOwnPropertyDescriptor(prototype, 'value').set.call(el, text);
      el.dispatchEvent(new InputEvent('input', {bubbles:true, composed:true, inputType:'insertReplacementText'}));
      el.dispatchEvent(new Event('change', {bubbles:true}));
      if (!el.isConnected || el.value !== text) throw new Error('Field value could not be verified.');
      if (submit) el.focus();
    },
    researchBlock: () => {
      if (captcha()) return 'captcha';
      const excerpt = (document.body ? read(document.body) : '').slice(0,800).toLowerCase();
      if (excerpt.includes('verify you are human') || excerpt.includes('unusual traffic')) return 'blocked';
      return [...document.querySelectorAll('input[type=password]')].some(visible) ? 'signin' : '';
    },
    search: source => {
      const hits = [];
      for (const item of document.querySelectorAll('#b_results > li.b_algo, li.b_algo')) {
        const link = item.querySelector('h2 a[href]');
        if (!link || !visible(link)) continue;
        let url;
        try { url = new URL(link.getAttribute('href'), source); } catch (_) { continue; }
        if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password) continue;
        const clean = (text, max) => text.replace(/\s+/g, ' ').trim().slice(0, max);
        const title = clean(read(link), 180);
        if (!title) continue;
        const excerpt = item.querySelector('.b_caption p, .b_lineclamp2, p');
        hits.push({title, url:url.href, snippet:excerpt ? clean(read(excerpt), 240) : ''});
        if (hits.length >= 5) break;
      }
      return hits;
    }
  };
})()
