import deepseek from './logos/deepseek.svg?raw';
import meta from './logos/meta.svg?raw';
import mimo from './logos/mimo.svg?raw';
import minimax from './logos/minimax.svg?raw';
import mistral from './logos/mistral.svg?raw';
import moonshot from './logos/moonshot.svg?raw';
import qwen from './logos/qwen.svg?raw';
import { BASE_LOGOS, parseLogo, type Logo } from './baseLogos';
import type { Vendor } from './vendor';

export { parseLogo, type Logo } from './baseLogos';

export const LOGOS: Record<Vendor, Logo> = {
  ...BASE_LOGOS,
  deepseek: parseLogo(deepseek),
  meta: parseLogo(meta),
  mimo: parseLogo(mimo),
  minimax: parseLogo(minimax),
  mistral: parseLogo(mistral),
  moonshot: parseLogo(moonshot),
  qwen: parseLogo(qwen)
};
