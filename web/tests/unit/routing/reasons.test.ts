import { describe, expect, test } from 'vitest';
import { detailText, queueReasonLabel, reasonText, refusalText, utcClock, verdictLabel } from '#lib/routing/reasons.js';
import { asDecision, routeLine, skippedText } from '#lib/routing/decision.js';

const NOW = Date.UTC(2026, 10, 6, 12, 0);
const N = ' ';

describe('reason translation', () => {
  test('limit over threshold names provider, window and both numbers', () => {
    expect(reasonText('codex weekly 83% > 80%', NOW)).toBe(`Codex — неделя 83${N}% при пороге 80${N}%`);
    expect(reasonText('claude five_hour 96.5% > 95%', NOW)).toBe(`Claude — 5 часов 96,5${N}% при пороге 95${N}%`);
    expect(reasonText('opencode monthly 99% > 95%', NOW)).toBe(`OpenCode — месяц 99${N}% при пороге 95${N}%`);
    expect(reasonText('claude weekly_fable 96% > 90%', NOW)).toBe(`Claude — Fable, неделя 96${N}% при пороге 90${N}%`);
  });

  test('projected threshold crossing names the window, now, projection, task length and threshold', () => {
    expect(reasonText('weekly 72% now, projected 84% in 60 min > 80%', NOW)).toBe(`неделя 72${N}%, через 60${N}мин будет ~84${N}% при пороге 80${N}%`);
    expect(reasonText('five-hour 40% now, projected 97% in 90 min > 95%', NOW)).toBe(`5 ч 40${N}%, через 90${N}мин будет ~97${N}% при пороге 95${N}%`);
    expect(reasonText('monthly 88% now, projected 91% in 1440 min > 90%.', NOW)).toBe(`месяц 88${N}%, через 1440${N}мин будет ~91${N}% при пороге 90${N}%`);
    expect(reasonText('codex weekly 72% now, projected 84% in 60 min > 80%', NOW)).toBe(`Codex — неделя 72${N}%, через 60${N}мин будет ~84${N}% при пороге 80${N}%`);
    expect(reasonText('claude weekly_fable 88% now, projected 94% in 60 min > 90%', NOW)).toBe(`Claude — Fable, неделя 88${N}%, через 60${N}мин будет ~94${N}% при пороге 90${N}%`);
    // Незнакомое окно не переводится наполовину.
    expect(reasonText('daily 72% now, projected 84% in 60 min > 80%', NOW)).toBe('daily 72% now, projected 84% in 60 min > 80%');
    expect(verdictLabel('projected_over_threshold')).toBe('превысит порог');
  });

  test('quota pause converts the hub UTC clock to local time', () => {
    expect(reasonText('quota paused until 18:40 UTC', NOW)).toBe(`квота на паузе до ${utcClock('18:40', NOW)}`);
    expect(reasonText('quota paused', NOW)).toBe('квота на паузе');
  });

  test('busy pairs, whitelist, catalog and workdir', () => {
    expect(reasonText('2 of 2 opencode-go/muse-spark-1.3-contributor sessions busy')).toBe('занято 2 из 2 сессий muse-spark-1.3-contributor');
    expect(reasonText("not in the owner's list")).toBe('не в белом списке владельца');
    expect(reasonText('not available on this machine')).toBe('нет на этой машине');
    expect(reasonText('excluded for workdir /srv/prod')).toBe('исключена для каталога /srv/prod');
  });

  test('unknown limits with and without the observation age', () => {
    expect(reasonText('codex weekly limits unknown (observed 2 h ago)')).toBe(`лимиты Codex (неделя) неизвестны: последнее наблюдение 2${N}ч назад`);
    expect(reasonText('claude five_hour limits unknown')).toBe('лимиты Claude (5 часов) неизвестны');
    expect(reasonText('limits unknown')).toBe('лимиты неизвестны');
  });

  test('levels, effort and permission mode', () => {
    expect(reasonText('level xhigh not in candidate levels')).toBe('уровень xhigh не входит в уровни кандидата');
    expect(reasonText('effort Some("max") not available for model opus')).toBe('усилие max недоступно для модели Opus');
    expect(reasonText('permission mode plan not available for opencode')).toBe('режим разрешений plan недоступен для opencode');
  });

  test('binding conflicts and legacy uncertainty are explained in Russian', () => {
    expect(
      reasonText('quota binding conflict for pi/openai-codex/gpt-6.1-sol: manual target opencode@old is unavailable; fix the binding')
    ).toBe('Конфликт привязки Pi · openai-codex/gpt-6.1-sol: выбранная вручную пара opencode@old больше не предлагается; исправьте привязку');
    expect(
      reasonText('quota binding conflict for pi/openai-codex/gpt-6.1-sol: target account work differs from local source owner; choose a binding')
    ).toContain('автоматическая метка work расходится с локальным источником owner');
    expect(
      reasonText('quota binding conflict for codex/gpt-6.1-sol: native source cannot be redirected to claude@owner')
    ).toContain('нативный источник нельзя перенаправить на claude@owner');
    expect(
      reasonText('quota binding conflict for pi/kimi-coding/k3: multiple local accounts work,owner on the target machine; choose a binding')
    ).toContain('несколько локальных меток');
    expect(reasonText('quota binding conflict for pi/openai-codex/gpt-6.1-sol: stored binding rule is invalid')).toContain('сбросьте его');
    expect(reasonText('model id lacks a non-empty provider prefix')).toContain('префикса провайдера');
    expect(verdictLabel('quota_conflict')).toBe('конфликт привязки');
  });

  test('unknown reasons stay as they are', () => {
    expect(reasonText('something brand new happened')).toBe('something brand new happened');
    expect(reasonText('')).toBe('');
    expect(reasonText(null)).toBe('');
  });

  test('queue detail: rate, guard parts and cleanup candidates', () => {
    expect(detailText('10 spawns in the last hour; the next slot opens at 14:32 UTC', NOW)).toBe(
      `10 запусков за час, следующий в ${utcClock('14:32', NOW)}`
    );
    expect(detailText('disk 12 GB free < 30 GB; load 2.1 > 1.5 per core.')).toBe(
      `диск: свободно 12${N}ГБ при минимуме 30${N}ГБ; нагрузка 2,1 на ядро при пороге 1,5`
    );
    expect(
      detailText('disk 12 GB free < 30 GB. T3 idle 3 h, T4 stopped 5 h: session_accept frees their worktrees and target dirs')
    ).toBe(`диск: свободно 12${N}ГБ при минимуме 30${N}ГБ. Место освободит приём результата: «T3» простаивает 3${N}ч, «T4» остановлена 5${N}ч`);
    expect(detailText('memory 2 GB available < 4 GB; disk 4% free < 10%')).toBe(
      `память: доступно 2${N}ГБ при минимуме 4${N}ГБ; диск: свободно 4${N}% при минимуме 10${N}%`
    );
  });

  test('start-now refusal names the code in Russian and falls back to the message', () => {
    expect(refusalText('not_in_whitelist', "This pair is not in the owner's spawn whitelist")).toBe(
      'не в белом списке владельца'
    );
    expect(refusalText('machine_unavailable', 'The machine is not available')).toBe('машина недоступна');
    expect(refusalText('brand_new_code', 'Новое объяснение')).toBe('Новое объяснение');
    expect(refusalText('brand_new_code', '')).toBe('');
  });

  test('remote spawn has its own words for the offline target and the closed switch', () => {
    expect(queueReasonLabel('machine_offline')).toBe('машина запуска не в сети');
    expect(refusalText('remote_work_disabled', 'x')).toBe('машина не принимает работу других машин');
  });

  test('queue reasons and verdicts have Russian labels', () => {
    expect(queueReasonLabel('rate')).toBe('частота запусков');
    expect(queueReasonLabel('resources')).toBe('машина занята');
    expect(queueReasonLabel('children')).toBe('Ждёт');
    expect(queueReasonLabel('stagger')).toBe('Ждёт');
    expect(detailText('6 of 6 delegates are working')).toBe('уже работают 6 помощников');
    expect(detailText('the previous child started less than 20s ago')).toBe('пауза между запусками');
    expect(queueReasonLabel('weird')).toBe('weird');
    expect(verdictLabel('chosen')).toBe('выбран');
    expect(verdictLabel('parallel_busy')).toBe('занят');
  });
});

describe('route line', () => {
  const decision = asDecision({
    policy_revision: 3,
    task_type: 'bugfix',
    harness: 'opencode',
    model: 'opencode-go/deepseek-v4.1-flash',
    effort: 'high',
    considered: [
      { harness: 'codex', model: 'default', verdict: 'limits_over', reason: 'codex weekly 83% > 80%' },
      { harness: 'opencode', model: 'opencode-go/deepseek-v4.1-flash', verdict: 'chosen', reason: '' }
    ]
  })!;

  test('names the route, the chosen pair and skipped candidates', () => {
    const titles = (harness: string, model: string) => (model.includes('deepseek') ? 'DeepSeek' : undefined);
    expect(routeLine(decision, 'Исправление', titles)).toBe(`Маршрут «Исправление»: DeepSeek · высокое. Пропущен: Codex — неделя 83${N}% при пороге 80${N}%`);
  });

  test('falls back to the task key and model id', () => {
    expect(routeLine({ ...decision, considered: [] }, '')).toBe('Маршрут «bugfix»: deepseek-v4.1-flash · высокое');
  });

  test('skipped text names the provider for limits and the pair otherwise', () => {
    expect(skippedText({ harness: 'claude_code', model: 'opus', verdict: 'limits_over', reason: 'claude weekly 91% > 90%' })).toBe(
      `Claude — неделя 91${N}% при пороге 90${N}%`
    );
    expect(skippedText({ harness: 'claude_code', model: 'opus', verdict: 'skipped', reason: "not in the owner's list" })).toBe(
      'Opus — не в белом списке владельца'
    );
  });

  test('rejects values that are not decisions', () => {
    expect(asDecision(null)).toBeNull();
    expect(asDecision({ task_type: 1 })).toBeNull();
  });
});
