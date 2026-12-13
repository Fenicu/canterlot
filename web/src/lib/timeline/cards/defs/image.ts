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

/** Известную ошибку воркера показываем по-русски; исходная строка остаётся в `data.error`. */
export function imageErrorText(error: string): string {
  if (error === 'Image generation limit reached') return 'Лимит генерации картинок исчерпан';
  if (error === 'image_generation failed: failed') return 'Генерация картинки не удалась';
  return error;
}

export const image: CardLogic<ImageData> = {
  // Карточка держит медиа сама: без этого правила лента отдала бы блок обычному инструменту.
  media: true,
  label: 'Картинка',
  parse(call) {
    // У Codex подсказка — текст вызова, а не JSON; история может отдать только начало.
    const raw = call.block.state === 'final' || call.block.state === 'incomplete' ? call.block.text.trim() : '';
    const text = call.hasInput ? '' : raw;
    // У воркера подсказка всегда в тексте вызова, а ошибка — в связанном результате;
    // состояние ошибки не должно стирать подсказку. Старые блоки без результата остаются `done`.
    const prompt = text || call.argument.trim() || str(call.input.prompt).trim();
    // Типизированная ошибка без подсказки — всё равно карточка с ошибкой; здоровый пустой вызов уходит в обычный блок.
    if (!prompt && call.block.media.length === 0 && call.state !== 'error') return null;
    return {
      prompt,
      cut: call.partial && prompt.length > 0,
      error: call.state === 'error' ? hubError(call.output) || 'ошибка' : ''
    };
  },
  summary: (_call, data) => (data.prompt ? `Картинка: ${firstLine(data.prompt)}` : 'Картинка')
};
