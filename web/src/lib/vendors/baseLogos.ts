import anthropic from './logos/anthropic.svg?raw';
import openai from './logos/openai.svg?raw';
import opencode from './logos/opencode.svg?raw';
import pi from './logos/pi.svg?raw';
import kimi from './logos/kimi.svg?raw';
import gemini from './logos/gemini.svg?raw';
import zai from './logos/zai.svg?raw';
import xai from './logos/xai.svg?raw';

/** Знак вендора: контуры одного цвета, цвет задаёт аватар. */
export interface Logo {
  viewBox: string;
  evenodd: boolean;
  paths: string[];
}

/** Разбирает монохромный SVG из lobehub: только `viewBox`, правило заливки и контуры `path`. */
export function parseLogo(svg: string): Logo {
  const viewBox = /viewBox="([^"]+)"/.exec(svg)?.[1] ?? '0 0 24 24';
  const evenodd = /<svg[^>]*fill-rule="evenodd"/.test(svg);
  const paths = [...svg.matchAll(/<path\b[^>]*\bd="([^"]+)"/g)].map((match) => match[1] ?? '');
  return { viewBox, evenodd, paths: paths.filter(Boolean) };
}

export const BASE_LOGOS = {
  anthropic: parseLogo(anthropic),
  openai: parseLogo(openai),
  opencode: parseLogo(opencode),
  pi: parseLogo(pi),
  kimi: parseLogo(kimi),
  gemini: parseLogo(gemini),
  zai: parseLogo(zai),
  xai: parseLogo(xai)
};
