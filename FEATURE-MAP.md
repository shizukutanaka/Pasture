# Pasture 機能地図（FEATURE-MAP）

この文書は、曖昧なバグ報告を受けたエージェントが自力で該当機能へ辿り、再現できるようにするための地図である。
記載は現行コード（測定基準 HEAD `01f2583e0bcb285cc561776229ef899e86c87ea7`）の実測に基づく。README の宣伝文句ではなく、`src/` のコマンド分岐・HTTP ディスパッチ・設定パーサ・ダッシュボード HTML から起こしている。コードに存在しない機能は載せていない。

**現行の約束（地図の前提）**
- Pasture は単一バイナリの OpenAI 互換ルーティングプロキシ。既定ビルドは std-only / 依存ゼロで、cloud/TLS は Cargo feature `cloud` を付けた時だけ有効（`Cargo.toml`）。
- 既定の待受けは `127.0.0.1:8645`。`serve`/`up` の `--addr` または `PASTURE_LISTEN_ADDR` で変更できる。
- ルーティングは `src/routing.rs` の決定的なルール。機密と判定された入力は既定で cloud に送らない。
- cloud API キーは環境変数から読むだけで、設定表示・ログ・コスト記録には出さない。
- この地図は挙動の契約書ではない。契約は `SPEC.md`、設計判断は `ARCHITECTURE.md` を参照する。

**見方**
- 「到達方法」は、CLI ならそのまま実行するコマンド、HTTP なら `curl` 相当のメソッドとパス、ダッシュボードなら画面上の操作。
- 「識別子」は、Rust のモジュール/型/関数/定数、HTML の要素 id、環境変数、ファイルパス。行番号は変わりやすいので載せない。
- CLI の入口は `src/main.rs` → `pasture::cli::run`（実体は `src/cli.rs`）。HTTP の入口は `Proxy::serve` → `Proxy::handle_connection`（`src/proxy.rs`）。
- 一般のキーボードショートカットは存在しない。ダッシュボードでは Bearer token 入力欄 `#token` で Enter を押すと `#token-save` 相当になるだけ。CLI の `--local` / `--cloud` / `--json` はフラグであり、キーボードショートカットではない。

---

## 1. 核の流れ（最初の成功まで）

ここでは「最初の成功」を二つに分ける。**routing 成功**は backend を呼ばず `pasture route` が decision を返すこと、**proxy 成功**は `POST /v1/chat/completions` が HTTP 200 と assistant content を返すこと。操作数は、利用者が打つコマンド 1 つ、またはアプリ内の 1 設定/1送信を 1 と数える。待ち時間、自動ダウンロード、別ターミナルを開く操作、テスト fixture 作成は数えていない。

| 起点と成功 | 数える手順 | 操作数 | 値の種類と観測結果 |
|---|---|---:|---|
| binary はある。backend 無しで routing decision を得る | `pasture route 'hello' --json` | 1 | **実測**（2026-12-14、Linux x86_64、release build v0.28.0、実コマンドは `./target/release/pasture route 'hello' --json`）。`route:"local"`、この環境の hardware-derived threshold は 300、estimated input 2 / predicted output 16 / total 18。backend 不参加 |
| local runtime は既に動いている。最初の proxied completion を得る | 1. `pasture serve` 2. `POST /v1/chat/completions` | 2 | **実測**。fake Ollama を local runtime 代役にし、`PASTURE_OLLAMA_PORT=19434 PASTURE_COST_LOG=/tmp/pasture-featuremap-cost.jsonl ./target/release/pasture serve --addr 127.0.0.1:18645` の後 curl した。HTTP 200、`x_pasture_route:"local"`、content `fake local answer`、usage 3+4 tokens。fake runtime 起動コマンドまで含めた検証 harness 全体では 3 コマンドだったが、fixture は利用者操作に数えない |
| binary はあるが local engine/model は無い。最初の proxied completion を得る | 1. `pasture up` 2. `POST /v1/chat/completions`（またはアプリから最初の送信） | 2 | **設計上の最小値・実機未検証**。`run_up` は `resolve_ollama_binary`、無ければ `ensure_ollama_binary`、engine 起動、missing model の `ollama pull`、最後に `run_serve` を行う。大きな engine/model download を伴う実機計測はしていない |
| binary も無い。最初の proxied completion を得る | 1. release binary を入手・展開 2. `pasture up` 3. 最初の request | 3 | **設計上の最小値・未検証**。OS 別の入手操作が 1 操作と数えられる場合の値。インストールスクリプト利用時の操作数は未確認 |
| binary はあり、アプリ連携まで含めたい | 1. `pasture up` 2. アプリの base_url を `http://127.0.0.1:8645/v1` に設定 3. アプリで送信 | 3 | **設計上の値・未検証**。アプリごとの UI 操作数は数えられないため、base_url 設定を 1 操作とした最小値。`pasture connect <app>` は手順表示だけで自動設定はしない |

`pasture up` がブロッキングな proxy 本体なので、request は別ターミナルまたは既存アプリから送る。cloud key が無くても simple prompt は local で成功し得るが、local runtime そのものは必要である（Pasture は model runner ではない）。

---

## 2. CLI 機能

CLI コマンドの一覧は `src/cli.rs` の `USAGE` と `run(args)` の `match command` が一次情報。強制ルートフラグは `parse_route_flag`、オプション値は `option_value`、位置引数は `positional` で読む。

| 機能 | 到達方法 | 識別子 | 実測上の注意 |
|---|---|---|---|
| ウェルカム/初回案内 | `pasture`（引数なし）または `pasture setup` | `i18n::t(.., "welcome")`、`run` / `run_doctor` | 引数なしは案内だけ。`setup` は案内後に doctor 相当の環境チェックへ進む |
| 環境診断 | `pasture doctor` | `run_doctor`、`doctor::probe_ollama`、`probe_openai`、`port_available`、`cost_log_problem` | ローカル backend、モデル、ポート、cloud キー有無、コストログ書込み、ハードウェア閾値を報告。問題数に応じ終了コード 0/1 |
| ローカル runtime 検出 | `pasture discover [--json]` | `run_discover`、`discover::known_runtimes`、`run_discovery` | Ollama / LM Studio / Jan / llama.cpp server / KoboldCPP / GPT4All / vLLM / Open WebUI を既定ポートに HTTP probe する |
| engine install/check | `pasture engine [--check]` | `run_engine`、`bootstrap::run_engine`、`BootstrapPlan`、`perform_bootstrap` | Ollama を GitHub Releases から `PASTURE_ENGINE_HOME` 下へ検証付きで導入し起動。`--check` は報告のみ |
| 一括起動 | `pasture up [--addr host:port]` | `run_up`、`run_serve` | ローカル engine 確認/必要なら bootstrap・起動、必要なら model pull、その後 proxy 起動。OpenAI 互換ローカル backend では server 到達を要求 |
| アプリ接続案内 | `pasture connect` / `pasture connect openwebui`（`continue` / `cursor` / `lmstudio` / `sdk` も可） | `run_connect`、`connect_text` | 各アプリ向けの base URL / 設定例を出す。未知 app は終了コード 2 |
| モデル推薦 | `pasture models` | `run_models`、`HardwareProfile::detect` | RAM/GPU 検出結果に応じたローカルモデル候補を表示するだけ。インストールはしない |
| ハードウェア表示 | `pasture hw` | `hardware_text`、`HardwareProfile::detect` | RAM、CPU threads、GPU/VRAM を表示 |
| ルート dry-run | `pasture route "<text>" [--json] [--local]`（`--cloud` も可） | `run_route`、`compute_route_preview`、`route_preview_text`、`route_preview_json` | backend を呼ばず routing decision・感度・推定 token・cost/budget 影響を表示。`--json` は HTTP `POST /v1/route` と同じ `pasture.route` 形 |
| 単発チャット | `pasture chat "<text>" [--local]`（`--cloud` も可） | `run_chat`、`chat_request`、`make_local_backend`、`make_cloud_backend` | router 経由で 1 回送る。通常の local path は terminal へ streaming 出力。cascade 条件を満たすと local scored completion の後に cloud escalation があり得る（その経路は最終回答を表示） |
| proxy 起動 | `pasture serve [--addr host:port]` | `run_serve`、`Proxy::serve` | HTTP プロキシを起動。起動時に cache/auth/local-only 等の有効状態を stderr に出す |
| routing eval | `pasture eval [--external file.jsonl] [--json]` | `run_eval`、`eval::run_eval`、`holdout_cases`、`cascade_holdout_cases` | built-in regression / held-out / cascade classifier を採点し、floor 未達や sensitive escalation で非ゼロ終了 |
| コスト集計 | `pasture stats [--json]` | `run_stats`、`cost::summarize_log`、`summarize_log_with_logprobs` | `PASTURE_COST_LOG` の JSONL を集計。`--json` は scripting 向け |
| 改善台帳 | `pasture improvements [path] [--review]` | `run_improvements`、`improve::summarize_ledger_log`、`for_each_ledger_entry` | 既定では `IMPROVEMENTS.jsonl`。`--review` は machine gate を通らなかった項目だけ表示 |
| 実効設定表示 | `pasture config` | `run_config`、`Config::default().with_config_file().with_env()` | secret 本体は出さず、cloud API key は set/unset だけ表示 |
| 自己更新 | `pasture update [--check]` | `run_update`、`update::run_update`、`perform_update` | release-build marker のある prebuilt binary だけ更新対象。`--check` は報告のみ |
| 閾値キャリブレーション | `pasture calibrate [--target R] [--sweep] [--logprob]` | `run_calibrate`、`run_calibrate_sweep`、`cost::calibrate_columns_log`、`calibrate_threshold`、`calibrate_logprob_threshold` | cost log から `PASTURE_THRESHOLD` / `PASTURE_CASCADE_LOGPROB` の推奨値を出す。変更はしない |
| ラベル付き誤差率キャリブレーション | `pasture calibrate --error --labels f.jsonl [--target E]` / `pasture calibrate --auroc --labels f.jsonl` | `run_calibrate_error`、`run_calibrate_auroc`、`calibrate::ErrorCurve`、`signal_auroc` | `{logprob, correct}` ラベルから cascade 信号の品質/閾値を評価 |
| ラベル作成 | `pasture label --prompts f [--out f]` | `run_label` | prompts にローカル回答させ、各回答の正誤を利用者に y/n/s/q で尋ね、`calibrate --error` 用のラベルファイルへ append する |
| version/help | `pasture version` / `pasture help` / `--help` / `-h` | `VERSION`、`USAGE` | unknown command は usage を出して終了コード 2 |

---

## 3. HTTP プロキシ機能

HTTP ディスパッチは `src/proxy.rs` の `Proxy::handle_connection`。パスの方法別許可は `route_allowed_methods`、既知パスに誤った method を送ると `405 Allow`、未知パスは `404`。`/v1/audio` と `/v1/images` は認識するが未実装で `501`。

| 機能 | 到達方法 | 識別子 | 実測上の注意 |
|---|---|---|---|
| chat completion（buffered） | `POST /v1/chat/completions` with JSON body | `Proxy::handle_chat`、`complete_buffered`、`run_completion`、`build_openai_response_with_injection` | OpenAI 形の応答。routing/cache/cascade/budget/privacy/pseudonymize/logging の主経路 |
| chat completion（streaming） | 同じ body で `"stream":true` | `stream_chat_to_socket`、`build_openai_chunk`、`sse_frame` | SSE を返す。exact/semantic cache hit は buffered response を SSE として replay する。cascade は stream には適用されない（先に local bytes を送ってしまうため）。`stream_options.include_usage` を parse して usage chunk を出せる |
| Idempotency-Key | `POST /v1/chat/completions` に `Idempotency-Key` header | `idempotency::IdempotencyStore` | buffered かつ成功応答だけ保存し、再送時に byte-for-byte replay。stream は replay しない。メモリ内・FIFO・再起動で消失 |
| OpenAI Responses API shim | `POST /v1/responses` | `handle_responses`、`build_responses_response` | `input` を messages へ翻訳して同じ routing pipeline を通す。text-only/non-streaming。`stream` や tools は `/v1/chat/completions` への案内付きで拒否 |
| Anthropic Messages API shim | `POST /v1/messages` | `handle_messages`、`build_messages_response` | `system`、text/`tool_use`/`tool_result` parts、`tools`/`tool_choice`、`stop_sequences` を内部形へ翻訳。streaming は拒否 |
| legacy text completion shim | `POST /v1/completions` | `handle_legacy_completion`、`build_legacy_completion_response` | `prompt` を chat message に写し、OpenAI legacy `text_completion` 形で返す |
| embeddings pass-through | `POST /v1/embeddings` | `handle_embeddings`、`Backend::embeddings`、`build_embeddings_response` | local backend にだけ転送。cloud escalation しない。Ollama では `/api/embed`、OpenAI 互換 local では `/v1/embeddings` |
| moderation compatibility stub | `POST /v1/moderations` | `handle_moderations`、`build_moderations_response` | moderation は実行しない。`model:"pasture-no-moderation"`、`x_pasture_moderated:false`。`flagged:false` は「未検査」意味 |
| routing preview | `POST /v1/route` | `handle_route_preview` | backend を呼ばず route/reason/sensitivity/token/cost/budget を返す |
| model list | `GET /v1/models` | `build_models_response` | 設定済み local model、cloud 有効時は cloud model を返す。fast local model は別のルーティング内部対象で、この一覧には追加されない。OpenAI 形 |
| model retrieve | `GET /v1/models/{id}` | `build_model_response` | configured model だけ返し、なければ 404 |
| deprecated engines alias | `GET /v1/engines` / `GET /v1/engines/{id}` | dispatch in `handle_connection` | `/v1/models` の alias |
| stats JSON | `GET /v1/stats` | `handle_stats`、`build_stats_response` | total/local/cloud/cache、rates、tokens、spend、cache gauges、budget、PII category tally、backend health、injection tally、savings、gateway fee estimate |
| history JSON | `GET /v1/history` | `handle_history`、`cost::daily_summaries_log` | cost log を UTC day ごとに最大 30 日分 rollup |
| Prometheus metrics | `GET /metrics` | `handle_metrics`、`build_metrics_response` | `pasture_*` series に加え、`gen_ai_client_token_usage_total` / `gen_ai_requests_total` alias も出す |
| health | `GET /health` | dispatch in `handle_connection` | `{"status":"ok","version":"..."}`。auth/rate-limit 対象外 |
| embedded dashboard | `GET /dashboard` または `GET /` | `dashboard::DASHBOARD_HTML` | static HTML shell。shell 自体は auth exempt だが、内部で叩く `/v1/stats` / `/v1/history` は通常の auth gate を通る |
| CORS preflight | `OPTIONS <path>` | `cors_preflight`、`route_allowed_methods` | `PASTURE_CORS_ORIGINS` が無効なら 404。有効時は allow-list / `*` に応じ 204 |
| HEAD | `HEAD <GET endpoint>` | `handle_connection` 内の HEAD→GET 分派 | GET と同じ header で body なし |

### 3.1 HTTP 到達時の共通ゲート

再現時は endpoint 以前にここで弾かれていないかを先に見る。

| ゲート | 識別子 | 実測上の挙動 |
|---|---|---|
| request read / framing / size cap | `http::read_request`、`read_chunked_body`、`DEFAULT_MAX_BODY_BYTES`、`max_body_bytes` | body は既定 16 MiB。超過は 413。`Transfer-Encoding: chunked` は decode し、Content-Length との併用や malformed framing は 400、未対応 coding は 501。header block 過大は 431、read timeout は 408 |
| Host/DNS rebinding guard | `host_validation_required`、`host_allowed`、`http::authority_host*` | loopback bind または `PASTURE_ALLOWED_HOSTS` 設定時に Host を検査。拒否は 403 |
| auth | `check_gate`、`http::auth_ok`、`constant_time_eq` | `PASTURE_AUTH_TOKEN` 設定時、exempt でない endpoint（`/v1/*` だけでなく `/metrics` も含む）へ `Authorization: Bearer <token>` を要求。`/health` と dashboard shell は exempt |
| rate limit | `ratelimit::RateLimiter`、`check_gate` | `PASTURE_RATE_LIMIT` requests/minute。超過は 429 + `Retry-After`。`/health` は exempt。`/v1/stats`・`/v1/history`・`/metrics` は rate-limit exempt だが auth は効く |
| Content-Type | `handle_connection` | POST で `Content-Type` があるのに `application/json` で始まらないと 415。欠如は許容 |
| response headers | `response_extra` | `Server: pasture/<version>` と `X-Request-ID`、計測した `X-Response-Time` を付ける。CORS と `X-RateLimit-*` はそれぞれ設定有効時 |
| access log | `http::append_access_log` | `PASTURE_ACCESS_LOG` 指定時、method/path(status)/ms/request id を JSONL に残す。query string と内容は残さない |

---

## 4. ルーティング・応答処理パイプライン

`POST /v1/chat/completions` の再現では、endpoint だけでなくこの順序を追う。中心は buffered が `Proxy::run_completion`、streaming が `Proxy::stream_chat_to_socket`。

### 4.1 routing decision

| 段階 | 識別子 | 実測上の挙動 |
|---|---|---|
| request framing | `frame_request`、`prepend_system_prompt`、`inject_context_into` | `PASTURE_SYSTEM_PROMPT`、次に `PASTURE_INJECT_CONTEXT` の date/OS system message を前置/merge。routing 前に適用 |
| privacy classification | `privacy::classify`、`CompletionRequest::privacy_text` | category label だけ返す。tool-call arguments も検査。sensitive かつ `PASTURE_ALLOW_SENSITIVE_CLOUD` 無効なら local 固定、local が無ければ routing error |
| model pin | `route_decision` | request `model` が `"local"` または configured local model なら Local、`"cloud"` または configured cloud model なら Cloud に強制 |
| deterministic engine | `RoutingEngine::decide_full` | skill override → hard signals → token threshold の順。閾値は `for_hardware` で capable GPU（VRAM 8000MB以上、または GPU の VRAM が未知）なら 2000、その他の GPU または RAM unknown/16GB以上なら 800、既知の小型 CPU-only なら 300。`PASTURE_THRESHOLD` で上書き |
| hard signals | `hard_signals_with` | `code`、`reasoning`、`format`、`multi_question`、`math`、`multi_step`。tool/function calling は `tools` signal。`PASTURE_STRUCTURED_LOCAL` は純 structured-output marker の強制 cloud を外す |
| skill override | `detect_skill`、`RoutingEngine::with_skills` | `code` / `math` / `reason` / `summarize` / `translate` を `local`/`cloud` に pin。tools 付き request では override しない |
| local circuit breaker | `local_health.should_attempt`、`track_local_call` | local が 3 連続失敗で Down。cooldown 内は natural Local を cloud へ redirect できる。ただし sensitive/model pin/local_only では redirect しない |
| cloud circuit breaker | `cloud_health.should_attempt`、`track_cloud_call` | cloud Down では natural Cloud を local へ redirect できる。両方 Down なら元 route を維持し、その request 自体が probe になる |
| known-hard difficulty signal | `difficulty::load_hard_prompts`、`similar_to_hard`、`Proxy::similar_to_hard` | `PASTURE_HARD_PROMPTS` の embedding centroid に近い plain prose を Local→Cloud へだけ動かす。local_only/privacy/cloud circuit では抑止 |
| budget/spike guard | `check_budget_and_spike`、`apply_budget_guard` | Cloud 決定時だけ適用。daily token budget 超過、または spike（`PASTURE_SPIKE_FACTOR × cloud 平均` 超過）で guard が発火し、`PASTURE_BUDGET_ACTION` の `local-only`/`warn`/`block` に従う。local-only でも local が unavailable/circuit-open なら cloud で続行する |

### 4.2 cache / serving strategy

| 機能 | 識別子 | 実測上の挙動 |
|---|---|---|
| exact-match cache | `cache::request_key`、`ResponseCache` | `PASTURE_CACHE` capacity > 0 で有効。model+messages+sampling 等の hash。FIFO + optional TTL。sensitive/time-sensitive は読み書きしない |
| semantic cache | `cache::SemanticCache`、`cosine_similarity`、`embedding_step` | `PASTURE_SEMANTIC_CACHE` > 0 で有効。local backend embeddings を使い cosine threshold `PASTURE_SEMANTIC_THRESHOLD`。model/sampling 不一致は hit にしない |
| semantic lexical second gate | `semantic_cache_min_lexical`、`lexical_fingerprint`、`jaccard_sorted` | `PASTURE_SEMANTIC_MIN_LEXICAL` > 0 の時、cosine hit に加え Jaccard token overlap の下限を要求 |
| time-sensitive cache bypass | `routing::is_time_sensitive` | 今日/現在/最新/株価/天気などの時間依存 prompt は exact/semantic cache を read/write とも bypass |
| cascade（buffered） | `cascade::should_escalate`、`complete_cascade` | `PASTURE_CASCADE` 有効かつ non-sensitive local route の時、local `complete_scored` を先に実行。mean logprob が閾値未満、または logprob 無しで low-confidence text heuristic なら cloud へ。cloud失敗/budget抑止では local answer を返す |
| dual-local fast model（buffered） | `fast_request`、`is_simple_prompt` | `PASTURE_LOCAL_FAST_MODEL` 設定時、buffered direct local path で hard signal がなく `PASTURE_FAST_THRESHOLD` 未満の local prompt を fast model に retarget |
| buffered cloud retry/fallback/local fallback | `complete_with_retry`、`complete_cloud_with_fallback` | buffered path で transient failure は `PASTURE_CLOUD_RETRY` 回 exponential backoff。primary が駄目なら fallback cloud provider、それも駄目なら local へ。local が無ければ error |
| direct local/cloud | `complete_direct` | routed backend へ送るだけ。local health/cloud health は `track_*_call` が記録 |

### 4.3 privacy / output processing

| 機能 | 識別子 | 実測上の挙動 |
|---|---|---|
| sensitivity categories | `privacy::classify` | `keyword`、`email`、`ip`、`credit_card`、`my_number`、`iban`、`phone`、`api_key`、`jwt`、`pem_key`、`url_credential`、`env_secret`。matched value は返さない |
| numeric/unicode normalization | `normalize_for_detection` | 全角数字・separator の folding、invisible chars 除去。分類は normalized text に対して行う |
| reversible pseudonymization | `pseudonymize::pseudonymize_messages`、`restore` | `PASTURE_PSEUDONYMIZE=1` かつ cloud-bound で PII を `<EMAIL_1>` 等に置換。response content と tool_calls を復元してから client/cache へ返す |
| streaming restore | `pseudonymize::StreamRestorer` | SSE delta 境界で token が分割されても復元できるよう buffering する |
| input PII tally | `output_scan::OutputPiiStats`（input 側にも共用）、`PASTURE_INPUT_PII_SCAN` | sensitive と分類された request の category label を tally。値は残さない |
| output PII tally | `OutputPiiStats::scan`、`PASTURE_OUTPUT_PII_SCAN` | response text 中の category label を tally。redact はしない |
| injection guard | `guard::classify_injection`、`GuardStats` | `off`/`flag`/`block`。flag は response `x_pasture_injection_flag` または leading SSE chunk、block は 400。normalization + base64/hex/ROT13 decode-and-rescreen がある |
| response shaping | `response.rs` の builders | OpenAI error/model/chat/chunk/usage、legacy completion、Responses、Messages、metrics 等の body を pure function で生成 |

---

## 5. provider / backend 連携

### 5.1 local backends

| backend | 到達/設定 | 識別子 | 実測上の注意 |
|---|---|---|---|
| Ollama | `PASTURE_LOCAL_BACKEND=ollama`（既定）、`PASTURE_OLLAMA_HOST` / `PASTURE_OLLAMA_PORT` / `PASTURE_LOCAL_MODEL` | `backend::OllamaBackend` | `/api/chat` で completion、stream では NDJSON を読む。`/api/embed` で embeddings。token count は `prompt_eval_count`/`eval_count` を優先。Ollama 0.12.11 以上では logprobs を cascade confidence に使う。upstream response framing は `parse_local_response_body`、stream の byte cap と終端検査は `read_streaming_response` |
| OpenAI-compatible local server | `PASTURE_LOCAL_BACKEND=lmstudio` / `openai` / `openai-compat`、`PASTURE_LOCAL_OPENAI_URL` | `backend::OpenAiCompatBackend` | LM Studio・llama.cpp server・vLLM・LocalAI 等を想定。configured model id を必ず送る。chat path から embeddings path を導出 |
| backend trait | 内部統一インターフェース | `backend::Backend`、`CompletionRequest`、`CompletionResponse`、`SamplingParams` | routing/proxy は provider 非依存。sampling、tools、tool_choice、response_format、message tool history を保持 |
| runtime discovery | `pasture discover` | `discover::RuntimeProbe` | Ollama 11434、LM Studio 1234、Jan 1337、llama.cpp 8080、KoboldCPP 5001、GPT4All 4891、vLLM 8000、Open WebUI 3000 を probe。Open WebUI は backend ではなく frontend として案内 |

### 5.2 cloud providers（`cloud` feature + BYOK）

| provider | 設定 | 識別子 | request/response 処理 |
|---|---|---|---|
| OpenAI | `PASTURE_CLOUD_PROVIDER=openai`、`PASTURE_OPENAI_API_KEY`、`PASTURE_CLOUD_MODEL` | `cloud::Provider::OpenAI` | host `api.openai.com`、path `/v1/chat/completions`。buffered response は `Provider::parse_response`、stream は `parse_openai_stream_line` / `read_sse_body`。usage chunk と streamed tool_calls を拾う |
| Anthropic | `PASTURE_CLOUD_PROVIDER=anthropic`（`claude` も可）、`PASTURE_ANTHROPIC_API_KEY` | `cloud::Provider::Anthropic` | host `api.anthropic.com`、path `/v1/messages`。system は top-level field へ分離。OpenAI tool schema/tool result を Anthropic block へ翻訳。stream は `parse_anthropic_stream_line` |
| Gemini | `PASTURE_CLOUD_PROVIDER=gemini`（`google` も可）、`PASTURE_GEMINI_API_KEY` | `cloud::Provider::Gemini` | host `generativelanguage.googleapis.com`、path `/v1beta/models/{model}:generateContent`。Gemini streaming は現行では buffered exchange を読み、client 側 stream には全文を 1 delta として出す |
| fallback cloud | `PASTURE_CLOUD_FALLBACK_PROVIDER` / `PASTURE_CLOUD_FALLBACK_MODEL` | `make_fallback_cloud_backend`、`complete_cloud_with_fallback` | primary cloud retry 尽後に secondary provider を試し、さらに local fallback。fallback model 未指定なら primary `cloud_model` を使う |
| cache-control hint | `PASTURE_CACHE_CONTROL=1` | `Provider::build_body_opts`、`HttpsCloudBackend::with_cache_control` | Anthropic system block に `cache_control: {"type":"ephemeral"}` を付ける。OpenAI では no-op |

cloud 応答処理で特にバグ再現に必要な識別子は、`read_sse_body`（SSE frame 読み）、`ToolCallAccumulator`（streamed tool_calls 集約）、`mean_logprob_from_openai`（OpenAI logprob抽出）、`anthropic_prompt_tokens`（usage 抽出）、`parse_http_response`/`dechunk`（HTTP応答処理）、`http_status_error`（status error 分類）。

---

## 6. ダッシュボード

`GET /dashboard`（または `/`）で配られるのは `src/dashboard.html` を `include_str!` した `dashboard::DASHBOARD_HTML`。外部 asset なしの単一ページで、browser 内 JS が 5 秒ごとに `/v1/stats` と `/v1/history` を polling する。JS が更新する動的な表示文字列は `textContent` 経由で書き込む（`txt` helper）。

| 画面要素 | 到達方法 | 識別子 |
|---|---|---|
| header/version/status | ページ上部 | `#version`、`#status`、`#status-text` |
| auth 入力 | stats が 401 を返した時に出る | `#auth`、`#token`、`#token-save`、sessionStorage key `pasture_token` |
| local/cloud split | 最初の card | `#local-pct`、`#bar-local`、`#bar-cloud`、`#n-local`、`#n-cloud`、`#n-total`、`#cloud-rate` |
| cloud spend/budget | 2 枚目の card | `#cost`、`#savings`、`#fee-openrouter`、`#fee-cloudflare`、`#bar-budget`、`#budget-text` |
| cache hit rate | 3 枚目の card | `#cache-pct`、`#cache-hm`、`#cache-occ`、`#sem-hm`、`#sem-occ` |
| backend health | 4 枚目の card | `#pill-local`、`#err-local`、`#pill-cloud`、`#err-cloud` |
| daily trend | Detail セクション上部 | `#trend`、`#trend-empty` |
| token detail | Detail セクション | `#tok-prompt`、`#tok-completion`、`#tok-budget` |
| PII categories | Detail セクション | `#pii-body`、`#pii-empty` |
| injection guard | Detail セクション | `#inj-body`、`#inj-empty` |
| polling/status | 自動 | `poll()`、`render()`、`renderTrend()`、`setStatus()`、constant `POLL_MS = 5000` |
| shortcut | token 欄で Enter | `#token` の `keydown` listener → `#token-save`.click |

---

## 7. 設定項目

設定の読み順は built-in defaults → optional config file → environment variables。入口は `Config::default().with_config_file().with_env()`。config file は `PASTURE_CONFIG` があればそれ、なければ `~/.config/pasture/config`（Windows 系では `USERPROFILE` ベース）。missing/unreadable file はエラーにしない。形式は `key = value`、未知 key は無視。

typo/数値不正は `config::env_warnings` が stderr に一度だけ警告する。認識される環境変数の全集合は `config::KNOWN_ENV` が一次情報。

### 7.1 core / backend / provider

| 環境変数 | 既定 | 対応 field / 識別子 | config file key |
|---|---|---|---|
| `PASTURE_CONFIG` | `~/.config/pasture/config` | `Config::config_file_path` | —（ファイル自身の場所） |
| `PASTURE_LISTEN_ADDR` | `127.0.0.1:8645` | `listen_addr` | `listen_addr` |
| `PASTURE_LOCAL_BACKEND` | `ollama` | `local_backend` | `local_backend` |
| `PASTURE_OLLAMA_HOST` | `127.0.0.1` | `ollama_host` | `ollama_host` |
| `PASTURE_OLLAMA_PORT` | `11434` | `ollama_port` | `ollama_port` |
| `PASTURE_LOCAL_OPENAI_URL` | `http://127.0.0.1:1234/v1` | `local_openai_url` | `local_openai_url` |
| `PASTURE_LOCAL_MODEL` | `llama3.2` | `local_model` | `local_model` |
| `PASTURE_LOCAL_TIMEOUT` | `120` sec | `local_timeout_secs` | `local_timeout` |
| `PASTURE_CLOUD_PROVIDER` | `openai` | `cloud_provider` | `cloud_provider` |
| `PASTURE_CLOUD_MODEL` | `gpt-4o-mini` | `cloud_model` | `cloud_model` |
| `PASTURE_OPENAI_API_KEY` | 未設定 | `cloud::api_key_from_env` | —（secret） |
| `PASTURE_ANTHROPIC_API_KEY` | 未設定 | `cloud::api_key_from_env` | —（secret） |
| `PASTURE_GEMINI_API_KEY` | 未設定 | `cloud::api_key_from_env` | —（secret） |
| `PASTURE_CLOUD_FALLBACK_PROVIDER` | 空=off | `cloud_fallback_provider` | `cloud_fallback_provider` |
| `PASTURE_CLOUD_FALLBACK_MODEL` | 空=primary model | `cloud_fallback_model` | `cloud_fallback_model` |
| `PASTURE_CLOUD_RETRY` | `2` | `cloud_retry` | `cloud_retry` |
| `PASTURE_CLOUD_PRICE_PER_1M` | `0,0` | `cloud_price_per_1m`、`parse_price_pair` | `cloud_price_per_1m` |
| `PASTURE_COST_LOG` | `pasture-cost.jsonl` | `cost_log_path` | `cost_log_path` |
| `PASTURE_LANG` | locale auto | `i18n::detect` | — |

### 7.2 routing / model selection

| 環境変数 | 既定 | 対応 field / 識別子 | config file key |
|---|---|---|---|
| `PASTURE_THRESHOLD` | hardware-derived | `threshold` | `threshold` |
| `PASTURE_RAM_MB` | auto detect | `hardware::detect_ram_mb` | — |
| `PASTURE_GPU_VRAM_MB` | auto detect (`nvidia-smi`) | `hardware::detect_gpu` | — |
| `PASTURE_LOCAL_ONLY` | off | `local_only`、`RoutingEngine::with_local_only` | `local_only` |
| `PASTURE_ALLOW_SENSITIVE_CLOUD` | off | `allow_sensitive_cloud` | `allow_sensitive_cloud` |
| `PASTURE_LOCAL_FAST_MODEL` | 空=off | `local_fast_model` | `local_fast_model` |
| `PASTURE_FAST_THRESHOLD` | `50` | `fast_threshold` | `fast_threshold` |
| `PASTURE_SKILLS` | 空=off | `skills`、`parse_skills` | `skills` |
| `PASTURE_STRUCTURED_LOCAL` | off | `structured_local`、`hard_signals_with` | —（config file parser には無い） |
| `PASTURE_HARD_PROMPTS` | 空=off | `hard_prompts` | `hard_prompts` |
| `PASTURE_HARD_THRESHOLD` | `0.85` | `hard_threshold` | `hard_threshold` |
| `PASTURE_SYSTEM_PROMPT` | 空 | `system_prompt` | `system_prompt` |
| `PASTURE_INJECT_CONTEXT` | off | `inject_context` | `inject_context` |

### 7.3 cascade / cache

| 環境変数 | 既定 | 対応 field / 識別子 | config file key |
|---|---|---|---|
| `PASTURE_CASCADE` | off | `cascade` | `cascade` |
| `PASTURE_CASCADE_LOGPROB` | `-1.0` | `cascade_logprob_threshold` | `cascade_logprob_threshold` |
| `PASTURE_CACHE` | `0` | `cache_size` | `cache_size` |
| `PASTURE_CACHE_TTL` | `0`（TTL無し） | `cache_ttl_secs` | `cache_ttl_secs` |
| `PASTURE_SEMANTIC_CACHE` | `0` | `semantic_cache_size` | `semantic_cache_size` |
| `PASTURE_SEMANTIC_THRESHOLD` | `0.92` | `semantic_cache_threshold` | `semantic_cache_threshold` |
| `PASTURE_SEMANTIC_MIN_LEXICAL` | `0.0` | `semantic_cache_min_lexical` | `semantic_cache_min_lexical` |
| `PASTURE_CACHE_CONTROL` | off | `cache_control` | `cache_control` |

### 7.4 security / limits / privacy

| 環境変数 | 既定 | 対応 field / 識別子 | config file key |
|---|---|---|---|
| `PASTURE_AUTH_TOKEN` | off | `auth_token` | `auth_token` |
| `PASTURE_RATE_LIMIT` | `0` | `rate_limit` | `rate_limit` |
| `PASTURE_CORS_ORIGINS` | 空=off | `cors_origins`、`CorsPolicy` | `cors_origins` |
| `PASTURE_ALLOWED_HOSTS` | 空 | `allowed_hosts` | `allowed_hosts` |
| `PASTURE_REQUEST_TIMEOUT` | `30` sec | `request_timeout_secs` | `request_timeout` |
| `PASTURE_MAX_BODY_BYTES` | `16777216` | `max_body_bytes` | `max_body_bytes` |
| `PASTURE_INJECTION_GUARD` | `off` | `injection_guard` | `injection_guard` |
| `PASTURE_PSEUDONYMIZE` | off | `pseudonymize` | `pseudonymize` |
| `PASTURE_OUTPUT_PII_SCAN` | off | `output_pii_scan` | —（config file parser には無い） |
| `PASTURE_INPUT_PII_SCAN` | off | `input_pii_scan` | —（config file parser には無い） |
| `PASTURE_BUDGET_DAILY_TOKENS` | `0` | `budget_daily_tokens` | `budget_daily_tokens` |
| `PASTURE_BUDGET_ACTION` | `local-only` | `budget_action` | `budget_action` |
| `PASTURE_SPIKE_FACTOR` | `50` | `spike_factor` | `spike_factor` |
| `PASTURE_HEALTH_COOLDOWN_SECS` | `30` | `health_cooldown_secs` | —（config file parser には無い） |

### 7.5 logs / update / engine install

| 環境変数 | 既定 | 対応 field / 識別子 | config file key |
|---|---|---|---|
| `PASTURE_ACCESS_LOG` | 空=off | `access_log` | `access_log` |
| `PASTURE_DECISION_LOG` | 空=off | `decision_log`、`decision_log::DecisionLogger` | —（config file parser には無い） |
| `PASTURE_OTEL_LOG` | 空=off | `otel_log` | `otel_log` |
| `PASTURE_UPDATE_API_BASE` | `https://api.github.com/repos/shizukutanaka/Pasture` | `update::api_base` / `DEFAULT_API_BASE` | — |
| `PASTURE_ENGINE_API_BASE` | `https://api.github.com/repos/ollama/ollama` | `bootstrap::engine_api_base` / `DEFAULT_ENGINE_API_BASE` | — |
| `PASTURE_ENGINE_HOME` | `~/.pasture/engines` | `bootstrap::engine_home` | — |

---

## 8. 上限と定数

「既定」は config/env で変更できる値、「固定」は現行 source に埋め込まれた値。設定可能な値についてコード側の別途上限が見えないものは、推測せず「コード上の別途上限なし」と明記する（`usize` 等の表現限界は製品上限として扱わない）。

| 対象 | 実効値 | 既定/固定 | 識別子と超過時の挙動 |
|---|---|---|---|
| listen address | `127.0.0.1:8645` | 既定 | `Config::default`/`listen_addr`。`serve --addr` または `PASTURE_LISTEN_ADDR` |
| worker / accept queue | workers = `available_parallelism` を 2..32 に clamp、queue = workers×4 | 固定式 | `Proxy::serve`。thread spawn は bounded、queue 満杯で accept loop は backpressure |
| request body | 16 MiB（16,777,216 bytes） | 既定 | `DEFAULT_MAX_BODY_BYTES`/`PASTURE_MAX_BODY_BYTES`。超過は 413。コード上の別途上限なし |
| request header block | 1 MiB（1,048,576 bytes）または 1000 fields | 固定 | `http::read_request`。超過は 431 |
| chunked request の size/trailer line | 8192 bytes | 固定 | `read_chunk_line`。超過は malformed body として 400 |
| keep-alive requests | 100 requests/connection | 固定 | `MAX_KEEPALIVE_REQUESTS`。到達後は connection を閉じる |
| client request socket timeout | 30 sec。0 = timeout 無し | 既定 | `PASTURE_REQUEST_TIMEOUT`/`request_timeout_secs`。read timeout は 408 |
| local backend timeout | 120 sec | 既定 | `PASTURE_LOCAL_TIMEOUT`/`local_timeout_secs` |
| JSON nesting | 128 段 | 固定 | `json::MAX_DEPTH`。超過は parse error（request では 400 系） |
| Idempotency-Key | header 値は先頭 255 chars、store は 1024 entries | 固定 | `http::read_request` の `.take(255)`、`idempotency::DEFAULT_CAPACITY`。memory-only/FIFO、成功応答のみ |
| local backend buffered response | 64 MiB（67,108,864 bytes） | 固定 | `backend::MAX_LOCAL_RESPONSE_BYTES`。超過は protocol error |
| local backend streaming response | headers 65,536 bytes、headers 込み total 64 MiB | 固定 | `backend::MAX_LOCAL_STREAM_RESPONSE_BYTES`、`read_streaming_response`。超過は protocol error。terminal `done` 無しの EOF も protocol error |
| cloud buffered response | 64 MiB | 固定（`cloud` feature） | `cloud::MAX_CLOUD_RESPONSE_BYTES` |
| cloud SSE stream | headers 65,536 bytes、body 64 MiB | 固定（`cloud` feature） | `cloud::MAX_SSE_RESPONSE_BYTES`、`read_sse_body` |
| doctor probe response | 64 MiB | 固定 | `doctor::MAX_DOCTOR_RESPONSE_BYTES` |
| self-update download | body 64 MiB + header allowance 64 KiB | 固定 | `update::MAX_DOWNLOAD_BYTES`、`HEADER_ALLOWANCE_BYTES` |
| engine archive download | 4 GiB | 固定 | `bootstrap::MAX_ENGINE_DOWNLOAD_BYTES`。HTTP response header は 64 KiB で拒否 |
| routing token threshold | capable GPU 2000、その他 GPU または RAM unknown/16GB以上 800、既知の小型 CPU-only 300 | hardware-derived 既定 | `RoutingEngine::for_hardware`。`PASTURE_THRESHOLD` で上書き |
| output-token estimate | floor 16、ceiling 4096。client `max_tokens` があればさらに cap | 固定式 | `routing::estimate_output_tokens`/`DEFAULT_OUTPUT_CEIL` |
| backend circuit breaker | 3 consecutive failures で Down、cooldown 既定 30 sec | failure 数は固定、cooldown は既定 | `BackendHealth::mark_unhealthy`/`should_attempt`、`PASTURE_HEALTH_COOLDOWN_SECS`。0 は breaker 無効 |
| exact/semantic cache | capacity は両方とも既定 0（off）。TTL 既定 0（無期限） | 既定 | `PASTURE_CACHE`、`PASTURE_SEMANTIC_CACHE`、`PASTURE_CACHE_TTL`。コード上の別途上限なし。memory-only FIFO |
| semantic cache score | cosine threshold 0.92、lexical second-gate 0.0（off） | 既定 | `PASTURE_SEMANTIC_THRESHOLD`、`PASTURE_SEMANTIC_MIN_LEXICAL` |
| history rollup | response は最新 30 UTC days | 固定 | `proxy::HISTORY_MAX_DAYS`。集計自体は全日を fold してから truncate |
| dashboard polling | 5000 ms | 固定 | `src/dashboard.html` の `POLL_MS` |
| cost log / access / decision / OTel logs | record/byte cap や rotation 無し | 上限なし（設計） | `CostRecord::append_to` 等は append-only。集計 reader は line-by-line fold するが古い record を落とさない |
| injection guard decode | total decode budget 256 KiB、1 run 64 KiB、depth 3、nodes 64 | 固定 | `guard::MAX_DECODE_BUDGET`、`MAX_DECODE_RUN`、`MAX_DECODE_DEPTH`、`MAX_DECODE_NODES` |
| calibration sample warning | 30 samples 未満で unreliable 警告 | 固定 | `cli::MIN_CALIBRATE_SAMPLE`。警告だけで計算は行う |
| calibration sweep targets | 0.05 / 0.10 / 0.20 / 0.30 / 0.50 | 固定 | `calibrate::DEFAULT_SWEEP_TARGETS` |
| eval floor | held-out 0.66、cascade held-out 0.47 | 固定 | `eval::HOLDOUT_ACCURACY_FLOOR`、`CASCADE_HOLDOUT_FLOOR` |
| Ollama logprob cascade対応 | 0.12.11 以上 | 固定 | `doctor::OLLAMA_LOGPROBS_MIN` |
| gateway fee estimate | OpenRouter 5.5% / minimum $0.80、Cloudflare Unified Billing 5% | 固定（2026-11-18 観測の公表値） | `cost::OPENROUTER_CREDIT_FEE_RATE`、`OPENROUTER_CREDIT_FEE_MIN_USD`、`CLOUDFLARE_UNIFIED_BILLING_FEE_RATE`。実請求ではなく counterfactual estimate |

---

## 9. 生成されるファイル・観測面

| 出力 | 到達方法 | 識別子 | 形式/注意 |
|---|---|---|---|
| cost log | proxy の completion 系 endpoint（`/v1/chat/completions` / shims）を実行。場所は `PASTURE_COST_LOG` | `cost::CostRecord::append_to` | JSONL: `ts`、`route`、`model`、`prompt_tokens`、`completion_tokens`、`cost_usd`、任意で `logprob`。本文/PII は入らない |
| access log | `PASTURE_ACCESS_LOG=<path>` | `http::append_access_log` | JSONL: `ts`、`method`、`path`（query 無し）、`status`、`ms`、任意で `request_id` |
| decision log | `PASTURE_DECISION_LOG=<path>` | `decision_log::DecisionLogger::log_decision` | routing signals/threshold/final route/reason。cache hit では記録されない設計 |
| OTel GenAI trace log | `PASTURE_OTEL_LOG=<path>` | `telemetry::Span::append_to` | JSONL span。`gen_ai.system/request.model/response.model/usage.*` と `pasture.route`。PII 無し |
| engine install tree | `pasture engine` / `pasture up` が必要時に install | `bootstrap::engine_home`、`managed_ollama_binary` | `PASTURE_ENGINE_HOME` 下の versioned `ollama-<tag>` |
| self-update staging/backup | `pasture update` | `update::perform_update`、`replace_binary`、`cleanup_stale_old` | checksum/version 検証後に binary を置換。source build は置換しない |

---

## 10. 主要内部モジュール対応表

バグ報告が「どの機能か」分かった後、実装箇所へ行くための対応。

| 領域 | ファイル | 主要識別子 |
|---|---|---|
| process entry / CLI | `src/main.rs`、`src/cli.rs` | `main`、`cli::run`、`USAGE`、`run_serve`、各 `run_*` |
| module exports | `src/lib.rs` | `pub mod ...`、`pub use backend/config/hardware/routing` |
| configuration | `src/config.rs` | `Config`、`KNOWN_ENV`、`NUMERIC_ENV`、`env_warnings`、`with_config_file`、`with_env`、`parse_skills` |
| HTTP server orchestration | `src/proxy.rs` | `Proxy`、`serve`、`handle_connection`、`route_decision`、`run_completion`、`stream_chat_to_socket` |
| HTTP wire layer | `src/http.rs` | `read_request`、`write_response`、`write_typed`、`write_sse_headers`、`auth_ok`、`append_access_log` |
| response body builders | `src/response.rs` | `build_openai_response*`、`build_openai_chunk`、`build_stats_response`、`build_metrics_response`、`sse_frame` |
| routing rules | `src/routing.rs` | `RoutingEngine`、`Route`、`Decision`、`estimate_tokens`、`hard_signals*`、`detect_skill`、`is_time_sensitive` |
| hardware detection | `src/hardware.rs` | `HardwareProfile::detect`、`GpuInfo`、各 parse helper |
| privacy classification | `src/privacy.rs` | `classify`、`SensitivityReport`、`*_spans` detectors、Luhn/My Number/IBAN validators |
| pseudonymization | `src/pseudonymize.rs` | `pseudonymize_messages`、`restore`、`StreamRestorer` |
| prompt injection guard | `src/guard.rs` | `classify_injection`、`InjectionRisk`、`normalize_for_guard`、`GuardStats` |
| backends | `src/backend.rs` | `Backend`、`OllamaBackend`、`OpenAiCompatBackend`、`CompletionRequest`、`SamplingParams` |
| cloud providers | `src/cloud.rs` | `Provider`、`HttpsCloudBackend`（feature `cloud`）、`read_sse_body`、`parse_*_stream_line` |
| exact/semantic cache | `src/cache.rs` | `ResponseCache`、`SemanticCache`、`request_key`、`sampling_key`、`cosine_similarity` |
| cascade confidence | `src/cascade.rs` | `should_escalate`、`is_low_confidence` |
| difficulty signal | `src/difficulty.rs` | `load_hard_prompts`、`similar_to_hard` |
| health/circuit breaker | `src/health.rs` | `BackendHealth`、`HealthStatus`、`should_attempt`、`mark_*` |
| rate limit | `src/ratelimit.rs` | `RateLimiter`、`allow`、`retry_after_secs`、`snapshot` |
| idempotency | `src/idempotency.rs` | `IdempotencyStore`、`DEFAULT_CAPACITY` |
| cost/accounting | `src/cost.rs` | `CostRecord`、`read_log`、`LogRecordReader`、`summarize_log`、`summarize_log_with_logprobs`、`calibrate_columns_log`、`daily_summaries_log`、`gateway_fee_estimate` |
| calibration | `src/calibrate.rs` | `calibrate_threshold`、`sweep_*`、`ErrorCurve`、`signal_auroc` |
| eval harness | `src/eval.rs` | `run_eval`、`default_cases`、`holdout_cases`、`cascade_holdout_cases` |
| diagnostics | `src/doctor.rs` | `probe_ollama`、`probe_openai`、`port_available`、`cost_log_problem` |
| runtime discovery | `src/discover.rs` | `known_runtimes`、`run_discovery` |
| engine bootstrap | `src/bootstrap.rs` | `run_engine`、`BootstrapPlan`、`perform_bootstrap`、`resolve_ollama_binary` |
| self update | `src/update.rs` | `run_update`、`perform_update`、`replace_binary`、`Sha256` |
| dashboard embedding | `src/dashboard.rs`、`src/dashboard.html` | `DASHBOARD_HTML`、上記 element ids |
| i18n | `src/i18n.rs` | `Lang`、`detect`、`t`、`tf` |
| JSON parser/serializer | `src/json.rs` | `JsonValue`、`parse`、`escape_string` |
| improvement ledger | `src/improve.rs` | `Improvement`、`read_ledger`、`fold_ledger`、`summarize_ledger_log`、`for_each_ledger_entry`、`partition_for_review` |
| decision audit | `src/decision_log.rs` | `DecisionLogger`、`DecisionEntry` |
| PII tallies | `src/output_scan.rs` | `OutputPiiStats` |
| OTel trace | `src/telemetry.rs` | `Span` |

---

## 11. 代表再現レシピ

バグ報告が曖昧な時は、まずどの面かを切り分ける。

| 報告の例 | 最短再現 |
|---|---|
| 「route がおかしい」 | backend 無しで `pasture route "<text>" --json`。HTTP 面なら `curl -X POST http://127.0.0.1:8645/v1/route -H 'Content-Type: application/json' -d '{"messages":[{"role":"user","content":"..."}]}'`（`model` を省略すれば pin されず natural route を見られる） |
| 「chat completion が通らない」 | `pasture doctor` → `pasture serve` → `curl -X POST .../v1/chat/completions` |
| 「stream が途中/形式不正」 | `"stream":true` の `/v1/chat/completions` を curl し、`stream_chat_to_socket` と provider 別 `parse_*_stream_line` を疑う |
| 「cache が効く/効かない」 | `PASTURE_CACHE=10` で同じ request を 2 回。`cache_hits/cache_misses` を `/v1/stats` で見る。time-sensitive か sensitive なら意図的に bypass |
| 「semantic cache の誤命中」 | `PASTURE_SEMANTIC_CACHE` + local embeddings backend が前提。`PASTURE_SEMANTIC_MIN_LEXICAL` を変え、`SemanticCache::find_similar` を見る |
| 「cloud に行く/行かない」 | `PASTURE_THRESHOLD`、hard signals、skill pin、`model:"local"/"cloud"`、circuit breaker、budget guard の順で切り分ける |
| 「PII が外に出た/マスクされない」 | `privacy::classify` の category、`PASTURE_PSEUDONYMIZE`、cloud-bound か、sensitive routing かを分ける。ログに値が出る設計はない |
| 「budget が効かない」 | `PASTURE_BUDGET_DAILY_TOKENS` / `PASTURE_BUDGET_ACTION` / `PASTURE_SPIKE_FACTOR` と `/v1/stats` の `budget_daily_tokens_used` / `budget_daily_tokens_limit` を見る。cascade escalation にも同じ guard が入る |
| 「dashboard が空/401」 | shell 自体は auth exempt。データは `/v1/stats` と `/v1/history` なので curl で同じ token を付けて確認。画面では `#auth`/`#token` |
| 「cloud fallback/retry」 | primary key/provider、fallback provider、retry count、circuit breaker状態を確認。buffered path の `complete_cloud_with_fallback` の順序は primary retry → fallback cloud → local |

---

## 12. 確かめ方（再測定手順）

### 12.1 識別子と設定表の drift check

```sh
# CLI コマンドの一次情報
rg -n 'const USAGE|match command|"doctor"|"serve"|"route"|"chat"' src/cli.rs
# env var 表の完全性: KNOWN_ENV の 60 件とこの地図の PASTURE_* を比較する
rg -n 'pub const KNOWN_ENV' src/config.rs
# dashboard element id の一次情報
rg -n 'id="|POLL_MS|pasture_token' src/dashboard.html
# endpoint dispatch の一次情報
rg -n 'route_allowed_methods|handle_connection|/v1/chat/completions|/v1/responses|/v1/messages|/v1/history' src/proxy.rs
```

この地図の Rust 識別子を機械的に点検するには、backtick 内の identifier らしい文字列を抽出し、leaf 名を `src/*.rs` に対して word-match させる。`#token` のような HTML id、CLI flag、環境変数は Rust 検索対象から外し、HTML id は `src/dashboard.html`、env var は `config::KNOWN_ENV` と照合する。2026-12-14 の改訂では、この方法で dashboard id 37 件すべてと、抽出した Rust identifier を確認した（`keydown`/`textContent`/`pasture_token` は Rust ではなく dashboard JS の識別子）。

### 12.2 核の流れの再測定

```sh
rustup run stable cargo build --release
./target/release/pasture route 'hello' --json
```

routing 成功の操作数は、この binary がある状態で後者の 1 コマンド。出力の `estimated_tokens` / `predicted_output_tokens` / `predicted_total_tokens` を表と比較する。threshold は hardware-derived なのでマシンが変われば 300/800/2000 のどれかに変わり得る。

proxy 成功は、local runtime 代役が `POST /api/chat` に対して次の最小 JSON を返せば再測定できる（stream 検証では NDJSON chunk と terminal `done:true` frame を返す）:

```json
{"message":{"role":"assistant","content":"fake local answer"},"done":true,"prompt_eval_count":3,"eval_count":4}
```

runtime 待受ポートを 19434 に合わせた場合:

```sh
PASTURE_OLLAMA_PORT=19434 PASTURE_COST_LOG=/tmp/pasture-featuremap-cost.jsonl \
  ./target/release/pasture serve --addr 127.0.0.1:18645
curl -X POST http://127.0.0.1:18645/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"messages":[{"role":"user","content":"hello"}]}'
```

成功条件は HTTP 200、`x_pasture_route:"local"`、assistant content が返ること。local runtime が既に動いている状態では `serve` と `curl` の 2 操作、runtime 起動も数える検証 harness では 3 操作と数える。実 Ollama/model download を含む `pasture up` の操作数は、ネットワークとハードウェアに依存するためこの地図では設計上の最小値であり、実機でやり直す場合は download 有無と失敗分岐を別記録に残す。

### 12.3 上限と定数の再確認

```sh
rg -n 'DEFAULT_MAX_BODY_BYTES|MAX_KEEPALIVE_REQUESTS|MAX_DEPTH|DEFAULT_CAPACITY|HISTORY_MAX_DAYS' src/http.rs src/proxy.rs src/json.rs src/idempotency.rs
rg -n 'MAX_LOCAL_RESPONSE_BYTES|MAX_LOCAL_STREAM_RESPONSE_BYTES|65_536' src/backend.rs
rg -n 'MAX_CLOUD_RESPONSE_BYTES|MAX_SSE_RESPONSE_BYTES|65_536' src/cloud.rs
rg -n 'MAX_DECODE_BUDGET|MAX_DECODE_RUN|MAX_DECODE_DEPTH|MAX_DECODE_NODES' src/guard.rs
rg -n 'DEFAULT_OUTPUT_CEIL|for_hardware|mark_unhealthy|should_attempt' src/routing.rs src/health.rs
rg -n 'MIN_CALIBRATE_SAMPLE|DEFAULT_SWEEP_TARGETS|HOLDOUT_ACCURACY_FLOOR|CASCADE_HOLDOUT_FLOOR|OLLAMA_LOGPROBS_MIN' src/cli.rs src/calibrate.rs src/eval.rs src/doctor.rs
```

`PASTURE_*` の既定値は `impl Default for Config`、環境変数の有無は `KNOWN_ENV`、config file key は `Config::apply`/`with_env` の分岐を見る。費用定数だけは外部公表値なので、source comment の観測日（現行 2026-11-18）も一緒に確認する。

### 12.4 回帰テストと E2E

```sh
rustup run stable cargo fmt --check
rustup run stable cargo test
rustup run stable cargo clippy --all-targets -- -D warnings
./target/release/pasture eval
```

`cargo test` の total は suite ごとの `test result` を合算する。現行構成は lib tests、`tests/calibration_conformance.rs`、`tests/cli_onboarding.rs` の 3 系統。この改訂ではコミット前に全走した結果を最終報告へ記録し、地図には恒久的な合格数は書かない（合格数はコミットごとに変わるため）。
