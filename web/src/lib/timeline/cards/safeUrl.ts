// Безопасный http(s)-адрес для внешних ссылок карточек: без userinfo, query и fragment.
export function safeHttpUrl(raw: string): string {
  const text = raw.trim();
  if (!text) return '';
  try {
    const url = new URL(text);
    if (url.protocol !== 'http:' && url.protocol !== 'https:') return '';
    url.username = '';
    url.password = '';
    url.search = '';
    url.hash = '';
    return url.href;
  } catch {
    return '';
  }
}
