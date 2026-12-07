// Картинка Codex (`image_generation`): подсказка в тексте вызова, сама картинка — медиа блока.
import { str } from '../json';
import { firstLine, hubError } from '../copy';
import type { CardLogic } from '../types';

export interface ImageData {
  prompt: string;
  /** Текст вызова оборван: хвост подсказки не пришёл. */
  cut: boolean;
  error: string;
}

export const image: CardLogic<ImageData> = {
  // Карточка держит медиа сама: без этого правила лента отдала бы блок обычному инструменту.
  media: true,
  label: 'Картинка',
  parse(call) {
    // У Codex подсказка — текст вызова, а не JSON; история может отдать только начало.
    const raw = call.block.state === 'final' || call.block.state === 'incomplete' ? call.block.text.trim() : '';
    const text = call.hasInput ? '' : raw;
    const prompt = (call.state === 'error' ? '' : text) || call.argument.trim() || str(call.input.prompt).trim();
    if (!prompt && call.block.media.length === 0) return null;
    return {
      prompt,
      cut: call.partial && prompt.length > 0,
      error: call.state === 'error' ? hubError(call.output) || 'ошибка' : ''
    };
  },
  summary: (_call, data) => (data.prompt ? `Картинка: ${firstLine(data.prompt)}` : 'Картинка')
};
