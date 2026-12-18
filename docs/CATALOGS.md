# Model catalogs of the services

What each service says about listing its models, read from its official documentation on
2026-11-28. Model ids and prices change every few months and the pages do not always agree with each
other, so **Kellu fixes none of them in code**: `kellu models` reads the listing live with your key
(one `GET`, no tokens spent) and shows it as the service reported it. Treat everything below as the
shape of the contract, not as a price list.

| Service | Listing | Auth | Fields used | Prices in the listing |
|---|---|---|---|---|
| Google (Gemini API) | `GET /v1beta/models?pageSize=1000`, pages by `nextPageToken` | `x-goog-api-key` header | `name` (`models/...`), `displayName`, `inputTokenLimit`, `outputTokenLimit`, `supportedGenerationMethods` | none |
| OpenRouter | `GET /api/v1/models` | `Authorization: Bearer` | `id`, `name`, `context_length`, `top_provider.max_completion_tokens`, `architecture.output_modalities`, `expiration_date`, `pricing` | USD **per token**, as strings; `-1` means "depends on routing" |
| DeepSeek | `GET /models` | Bearer | `id`; optional `context_window`, `max_output_tokens`, `output_modalities` | none |
| Groq | `GET /openai/v1/models` | Bearer | `id`, `context_window`, `max_completion_tokens`; the fields are not documented. Observed on 2026-12-17: the answer also carries `pricing.prompt` and `pricing.completion` in the OpenRouter shape | read as USD per token like OpenRouter's; **the unit is not documented for Groq, so check it against Groq's pricing page before trusting it** |
| xAI | `GET /v1/models`, `/v1/language-models` | Bearer | `id`, `context_length` | USD **cents per 100 million tokens** (not read yet: the docs contradict themselves for images) |

Things worth knowing:

* Google lists **no prices**. They come from the pricing page and are written by the person in
  `config.toml` (`price_unit`, `price_input_per_mtok`, `price_output_per_mtok`). Some models have a
  second tier above 200k prompt tokens that a single price cannot express.
* Gemma is offered on the free tier only (the paid tier is "not available"), with demand limits. A
  paid Gemini model is the way to get dependable capacity.
* Google retires models on published dates and keeps `-latest`-style aliases that may not appear in
  the listing; `kellu models` says when the configured model is not listed.
* Prices are read from the listing when `pricing.prompt` and `pricing.completion` are plain numbers
  (OpenRouter documents the unit; Groq turned out to send the same fields, with the unit assumed). They are
  shown as "as the service says" and are never written to the configuration.

* **A listing is not access.** Google lists every model of the API, including ones a key cannot call
  because of its billing tier, preview programs or quota; only a real request tells. Google also
  lists image, speech and music models with the same `generateContent` method as the text ones, so
  `kellu models` hides, by name only, ids containing `tts`, `image`, `lyria`, `live`, `transcribe`,
  `embedding`, `nano-banana`, `imagen` or `veo` (`--all` shows them).

Everything in a listing is untrusted data: ids must be a short token of `A-Za-z0-9 . _ - : / @ + ~`
(no `..`, no leading or trailing `/`), labels are cleaned and bounded, at most 3000 models and five
pages are kept, redirects are refused, and none of it reaches a prompt.
