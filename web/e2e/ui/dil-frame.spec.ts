import { writeFile } from 'node:fs/promises';
import type { Locator, Page, TestInfo } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { Feed } from '../../testing/fixtures/feed-cards';
import { expect, test } from './fixtures';

test.use({ reducedMotion: 'reduce', serviceWorkers: 'block' });

const OWNER = '00000000-0000-4000-8000-000000000107';
const TITLE = 'Скорость двух проверок';
const SHORT = '48 ms';
const LONG = '1850 ms';
const SUBTITLE = 'Время выполнения двух проверок на одинаковом вымышленном наборе данных';
const LEGEND = ['Локальная проверка', 'Полная проверка'];
const VARIANTS = [
  { title: `${TITLE} · без отступа в разметке`, open: '<box border gap={1}>', close: '</box>' },
  { title: `${TITLE} · заданный отступ`, open: '<box border gap={1} padding={4}>', close: '</box>' },
  { title: `${TITLE} · без рамки`, open: '<box gap={1}>', close: '</box>' },
  { title: `${TITLE} · заданный ноль`, open: '<box border gap={1} padding={0}>', close: '</box>' },
  { title: `${TITLE} · вложенная рамка`, open: '<box padding={4}><box border gap={1}>', close: '</box></box>' }
] as const;
const [omitted, padded, unframed, zero, nested] = VARIANTS;
type Variant = typeof VARIANTS[number];

function chart(value: string, width: number, ink: string) {
  return `<svg viewBox="0 0 360 52">
<rect x={14} y={14} width={${width}} height={24} rx={4} fill="${ink}"/>
<text x={${width + 22}} y={31} font-size={16} fill="default">${value}</text>
</svg>`;
}

function card(variant: Variant) {
  return `${variant.open}
<title size="2xl">${variant.title}</title>
<caption>${SUBTITLE}</caption>
${chart(SHORT, 136, 'success')}
${chart(LONG, 238, 'warning')}
<row gap={1}><badge color="success">${LEGEND[0]}</badge><badge color="warning">${LEGEND[1]}</badge></row>
${variant.close}`;
}

async function boot(page: Page, baseURL: string, testInfo: TestInfo, variants: readonly Variant[]) {
  const phone = testInfo.project.name === 'phone';
  const size = phone ? { width: 360, height: 800 } : { width: 2560, height: 1280 };
  await page.setViewportSize(size);
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const machine = seedMachine(api, { name: 'workstation', harnesses: [] });
  const conversation = seedConversation(api, {
    title: 'Сравнение времени проверок',
    harness: { id: 'pi', title: 'Pi', provider: 'pi' },
    model: 'mock/model',
    machine: { id: machine.id, name: machine.name }
  });
  const feed = new Feed(api, Date.parse('2026-11-20T12:00:00Z'));
  feed.input('Сравни две проверки');
  const input = feed.items[0]!;
  feed.block({
    content: variants.map(card).join('\n\n'),
    input_command_id: input.id,
    main_assistant_text: true
  });
  api.histories.set(conversation, feed.items);
  hub.reach(`conversation:${conversation}`, String(feed.seq));
  const otherOrigins: string[] = [];
  await page.context().route('**/*', (route) => {
    const url = new URL(route.request().url());
    if (url.origin !== new URL(baseURL).origin) {
      otherOrigins.push(url.origin);
      return route.abort();
    }
    if (url.pathname.startsWith('/api/')) return route.abort();
    return route.continue();
  });
  await installChatRoutes(page, hub, api, OWNER);

  await page.goto(`/c/${conversation}`);
  await expect(page.getByRole('heading', { name: 'Сравнение времени проверок', level: 1 })).toBeVisible({ timeout: 15_000 });
  const answer = page.locator('[data-dil-document="final"]');
  await expect(answer.getByRole('figure')).toHaveCount(variants.length, { timeout: 15_000 });
  await expect(answer.locator('[data-dil="literal"]')).toHaveCount(0);
  await page.evaluate(() => document.fonts.ready.then(() => undefined));
  const viewport = await page.evaluate(() => ({
    width: document.documentElement.clientWidth,
    uiScale: Number(getComputedStyle(document.documentElement).getPropertyValue('--ui-scale'))
  }));
  expect(viewport.width).toBe(size.width);
  if (phone) expect(viewport.uiScale).toBe(1);
  else expect(viewport.uiScale).toBeGreaterThan(1);
  return { answer, phone, viewport, otherOrigins };
}

function heading(answer: Locator, variant: Variant) {
  return answer.getByRole('heading', { name: variant.title, exact: true });
}

function figure(answer: Locator, variant: Variant) {
  return answer.getByRole('figure').filter({ hasText: variant.title });
}

async function frameGeometry(title: Locator) {
  return title.evaluate((node) => {
    const frame = node.closest<HTMLElement>('[data-dil="box"]')!;
    const rect = frame.getBoundingClientRect();
    const css = getComputedStyle(frame);
    const inner = {
      left: rect.left + parseFloat(css.borderLeftWidth),
      right: rect.right - parseFloat(css.borderRightWidth),
      top: rect.top + parseFloat(css.borderTopWidth),
      bottom: rect.bottom - parseFloat(css.borderBottomWidth)
    };
    const radiusPart = (value: string, span: number) =>
      value.endsWith('%') ? Number.parseFloat(value) * span / 100 : Number.parseFloat(value);
    function corner(leftInset: number, blockInset: number, radius: string, borderBlock: string) {
      const [x = '0px', y = x] = radius.split(/\s+/);
      const rx = radiusPart(x, rect.width) - parseFloat(css.borderLeftWidth);
      const ry = radiusPart(y, rect.height) - parseFloat(borderBlock);
      if (rx <= 0 || ry <= 0) return 0;
      // Значение больше единицы означает, что прямоугольник первой буквы
      // или плашки заходит в скругление внутренней границы рамки.
      return Math.hypot(Math.max(0, 1 - leftInset / rx), Math.max(0, 1 - blockInset / ry));
    }
    const first = document.createRange();
    const walker = document.createTreeWalker(node, NodeFilter.SHOW_TEXT, {
      acceptNode: (text) => text.textContent?.trim() ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_SKIP
    });
    const text = walker.nextNode() as Text;
    const start = text.data.search(/\S/);
    first.setStart(text, start);
    first.setEnd(text, start + 1);
    const letter = first.getBoundingClientRect();
    const titleLines = document.createRange();
    titleLines.selectNodeContents(node);
    const headingRects = [...titleLines.getClientRects()];
    const badges = [...frame.querySelectorAll<HTMLElement>('[data-dil="badge"]')].map((badge) => {
      const box = badge.getBoundingClientRect();
      const left = box.left - inner.left;
      const bottom = inner.bottom - box.bottom;
      return {
        label: badge.textContent?.trim(),
        left, bottom, right: inner.right - box.right,
        arc: corner(left, bottom, css.borderBottomLeftRadius, css.borderBottomWidth)
      };
    });
    const firstLeft = letter.left - inner.left;
    const firstTop = letter.top - inner.top;
    const parent = frame.parentElement?.closest<HTMLElement>('[data-dil="box"]');
    return {
      border: parseFloat(css.borderLeftWidth),
      padding: parseFloat(css.paddingLeft),
      parentPadding: parent ? parseFloat(getComputedStyle(parent).paddingLeft) : null,
      radius: css.borderTopLeftRadius,
      heading: {
        firstLeft, firstTop,
        left: Math.min(...headingRects.map((line) => line.left - inner.left)),
        right: Math.min(...headingRects.map((line) => inner.right - line.right)),
        wrappedLines: headingRects.length,
        arc: corner(firstLeft, firstTop, css.borderTopLeftRadius, css.borderTopWidth)
      },
      badges,
      width: { content: frame.scrollWidth, viewport: frame.clientWidth }
    };
  });
}

async function chatWidth(page: Page) {
  const width = await page.getByRole('log').evaluate((feed) => ({
    feed: feed.scrollWidth - feed.clientWidth,
    document: document.documentElement.scrollWidth - document.documentElement.clientWidth
  }));
  expect(width.feed, 'chat feed horizontal overflow').toBeLessThanOrEqual(1);
  expect(width.document, 'page horizontal overflow').toBeLessThanOrEqual(1);
  return width;
}

test('framed comparison without authored padding keeps heading and legend clear of the border', async ({ page, baseURL }, testInfo) => {
  const { answer, phone, viewport, otherOrigins } = await boot(page, baseURL!, testInfo, VARIANTS);
  const geometry = new Map<string, Awaited<ReturnType<typeof frameGeometry>>>();
  for (const variant of VARIANTS) {
    const title = heading(answer, variant);
    await expect(title).toBeVisible();
    await expect(figure(answer, variant).getByText(SUBTITLE, { exact: true })).toBeVisible();
    const output = await frameGeometry(title);
    geometry.set(variant.title, output);
    expect(output.badges.map((badge) => badge.label)).toEqual(LEGEND);
    expect(output.heading.left).toBeGreaterThanOrEqual(-1);
    expect(output.heading.right).toBeGreaterThanOrEqual(-1);
    expect(output.width.content).toBeLessThanOrEqual(output.width.viewport + 1);
  }
  const width = await chatWidth(page);
  await writeFile(testInfo.outputPath('frame-geometry.json'), JSON.stringify({ viewport, width, cards: Object.fromEntries(geometry) }, null, 2));
  await figure(answer, omitted).screenshot({ path: testInfo.outputPath('omitted.png') });
  await figure(answer, padded).screenshot({ path: testInfo.outputPath('padded-control.png') });
  expect(otherOrigins).toEqual([]);

  const withPadding = geometry.get(padded.title)!;
  expect(withPadding.border).toBeGreaterThan(0);
  expect(withPadding.heading.arc).toBeLessThan(1);
  expect(withPadding.badges.every((badge) => badge.bottom > 0.5 && badge.arc < 1)).toBe(true);
  if (phone) expect(withPadding.heading.wrappedLines).toBeGreaterThan(1);
  expect(geometry.get(unframed.title)).toMatchObject({ border: 0, padding: 0 });
  expect(geometry.get(zero.title)).toMatchObject({ padding: 0 });
  expect(geometry.get(zero.title)!.border).toBeGreaterThan(0);
  expect(geometry.get(nested.title)!.parentPadding).toBeGreaterThan(0);

  for (const variant of [omitted, nested]) {
    const output = geometry.get(variant.title)!;
    expect(output.border).toBeGreaterThan(0);
    expect.soft(output.heading.arc, `${variant.title}: first character clears the rounded corner`).toBeLessThanOrEqual(1.02);
    expect.soft(Math.min(...output.badges.map((badge) => badge.bottom)), `${variant.title}: legend clears the lower edge`).toBeGreaterThan(0.5);
    expect.soft(Math.max(...output.badges.map((badge) => badge.arc)), `${variant.title}: legend clears the rounded corner`).toBeLessThanOrEqual(1.02);
  }
});

async function diagramGeometry(region: Locator, value: string) {
  return region.evaluate((element, label) => {
    const svg = element.querySelector<SVGSVGElement>('svg')!;
    const text = [...svg.querySelectorAll<SVGTextElement>('text')].find((entry) => entry.textContent?.trim() === label)!;
    const view = svg.viewBox.baseVal;
    const bar = svg.querySelector('rect')!.getBBox();
    const user = text.getBBox();
    const clip = element.getBoundingClientRect();
    const drawable = svg.getBoundingClientRect();
    const ink = text.getBoundingClientRect();
    return {
      user: {
        afterBar: user.x - (bar.x + bar.width),
        left: user.x - view.x,
        right: view.x + view.width - (user.x + user.width),
        top: user.y - view.y,
        bottom: view.y + view.height - (user.y + user.height)
      },
      drawable: {
        left: ink.left - drawable.left, right: drawable.right - ink.right,
        top: ink.top - drawable.top, bottom: drawable.bottom - ink.bottom
      },
      visible: {
        left: ink.left - clip.left, right: clip.left + element.clientWidth - ink.right,
        top: ink.top - clip.top, bottom: clip.top + element.clientHeight - ink.bottom
      },
      localOverflow: element.scrollWidth - element.clientWidth,
      scrollLeft: element.scrollLeft
    };
  }, value);
}

function expectLabelFits(geometry: Awaited<ReturnType<typeof diagramGeometry>>) {
  expect(Math.min(...Object.values(geometry.user)), 'label fits in the declared viewBox beyond the bar').toBeGreaterThan(0);
  expect(Math.min(...Object.values(geometry.drawable)), 'rendered label fits in the SVG').toBeGreaterThanOrEqual(-0.5);
  expect(Math.min(...Object.values(geometry.visible)), 'label is within the visible scrollport').toBeGreaterThanOrEqual(-0.5);
}

test('short and four-digit SVG labels remain readable through local expansion and collapse', async ({ page, baseURL }, testInfo) => {
  const { answer, viewport, otherOrigins } = await boot(page, baseURL!, testInfo, [omitted, padded]);
  const measurements = [];
  const control = figure(answer, padded);
  const specimen = figure(answer, omitted);
  for (const value of [SHORT, LONG]) {
    const imageName = new RegExp(value);
    const regionName = 'Прокрутка схемы';
    const controlRegion = control.getByRole('region', { name: regionName }).filter({ has: page.getByRole('img', { name: imageName }) });
    const expandedRegion = specimen.getByRole('region', { name: regionName }).filter({ has: page.getByRole('img', { name: imageName }) });
    await expect(controlRegion.getByRole('img')).toBeVisible();
    await expect(expandedRegion.getByRole('img')).toBeVisible();
    const known = await diagramGeometry(controlRegion, value);
    expectLabelFits(known);
    const before = await diagramGeometry(expandedRegion, value);
    expectLabelFits(before);
    expect(before.localOverflow).toBeLessThanOrEqual(1);
    await chatWidth(page);

    const chartFrame = specimen.locator('[data-dil="svg-frame"]').filter({ has: page.getByRole('img', { name: imageName }) });
    const toggle = chartFrame.getByRole('button', { name: 'Увеличить схему' });
    await toggle.press('Enter');
    const collapse = chartFrame.getByRole('button', { name: 'Свернуть схему' });
    await expect(collapse).toHaveAttribute('aria-expanded', 'true');
    const expanded = await diagramGeometry(expandedRegion, value);
    expect(expanded.localOverflow, 'expanded diagram scrolls inside its own viewport').toBeGreaterThan(1);
    await expandedRegion.getByText(value, { exact: true }).evaluate((label) => {
      const region = label.closest<HTMLElement>('[data-dil="svg-scroll"]')!;
      const box = label.getBoundingClientRect();
      region.scrollLeft += box.left + box.width / 2 - region.getBoundingClientRect().left - region.clientWidth / 2;
    });
    const afterScroll = await diagramGeometry(expandedRegion, value);
    expect(afterScroll.scrollLeft).toBeGreaterThan(0);
    expectLabelFits(afterScroll);
    const expandedChat = await chatWidth(page);
    if (value === LONG) {
      await chartFrame.screenshot({ path: testInfo.outputPath('expanded-four-digit-label.png') });
    }

    await collapse.press('Enter');
    await expect(toggle).toHaveAttribute('aria-expanded', 'false');
    const afterCollapse = await diagramGeometry(expandedRegion, value);
    expectLabelFits(afterCollapse);
    expect(afterCollapse.localOverflow).toBeLessThanOrEqual(1);
    measurements.push({ value, known, before, expanded, afterScroll, afterCollapse, expandedChat });
  }
  expect(otherOrigins).toEqual([]);
  await writeFile(testInfo.outputPath('diagram-geometry.json'), JSON.stringify({ viewport, measurements }, null, 2));
  await specimen.screenshot({ path: testInfo.outputPath('collapsed-diagrams.png') });
  await chatWidth(page);
});
