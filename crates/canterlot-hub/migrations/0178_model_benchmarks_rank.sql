-- От Artificial Analysis нужны только индекс интеллекта и место в рейтинге:
-- скорость, время первого токена и цены API больше не хранятся. Место считается
-- при чтении снимка, поэтому новой колонки нет. Старые значения не переносятся:
-- снимок заменится следующим обновлением.
alter table model_benchmarks
    drop column output_tokens_per_second,
    drop column time_to_first_token_seconds,
    drop column price_input_per_1m,
    drop column price_output_per_1m;
