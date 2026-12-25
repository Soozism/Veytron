# کاتالوگ خطا

**هدف این سند:** کدهای خطای نرمال‌شده، دسته، شرط Retry، اسکیمای `details` و نگاشت CLI و MCP را قفل می‌کند.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. اصل راهنما

هر خطا یک کد پایدار ماشینی، یک دسته و یک پیام انسانی دارد.
خطای MCP و Tool بومی و Process خارجی همه به همین کاتالوگ نرمال می‌شوند.
صدا زننده بر اساس کد تصمیم می‌گیرد، هرگز بر اساس متن پیام.
وضعیت‌ها و رویدادها خطا نیستند و در بخش ۹ جدا آمده‌اند.

## ۲. ساختار خطا

```json
{
  "code": "provider_unavailable",
  "category": "availability",
  "message": "Provider is not running",
  "retryable": true,
  "correlation_id": "01J...",
  "execution_id": "01J...",
  "details": { "provider_id": "activity-tracker", "retry_after_ms": 5000 }
}
```

- `code` پایدار است و حذف یا تغییر معنای آن تغییر Major پروتکل است؛
- `category` یکی از این‌هاست: `request`، `contract`، `policy`، `security`،
  `availability`، `execution`، `event`، `workflow`، `storage`، `system`؛
- `retryable` در پیام ارسالی همیشه Boolean حل‌شده برای همان اجراست؛ شرط آن در
  جدول‌ها آمده است (بخش ۳) و صدا زننده شرط را دوباره حدس نمی‌زند؛
- `details` ساخت‌یافته است، کلیدهای الزامی هر کد در ستون `details` جدول‌هاست،
  و Secret و متن حساس و مسیر کامل فایل کاربر ندارد؛ کلید API مدل و متن Prompt و
  Context Agent هم هرگز در `details` نمی‌آیند و فقط شناسه‌ها و شمارنده‌ها ثبت می‌شوند؛
- `correlation_id` زنجیره تلاش‌ها را به هم وصل می‌کند و هر تلاش `execution_id` خودش را دارد؛
- خطای داخلی با جزئیات کامل فقط در Trace محلی دیده می‌شود.

## ۳. معنای Retryable در جدول‌ها

| مقدار | معنا |
|---|---|
| `نه` | تلاش دوباره خودکار ممنوع است |
| `بله` | اجرا شروع نشده یا اثر جانبی ندارد؛ تلاش دوباره با Backoff مجاز است |
| `فقط Idempotent/Keyed` | فقط اگر Capability از نوع `idempotent` است یا با همان Idempotency Key اجرا می‌شود؛ برای `non_idempotent` مقدار ارسالی `false` است |
| `وابسته` | مقدار را تعریف Tool یا گام Workflow تعیین می‌کند و در `details.retryable` همان اجرا حل شده است |

خطایی که پس از ثبت Intent و پیش از ثبت Outcome رخ دهد و معلوم نباشد اثر جانبی
انجام شده یا نه، `outcome_unknown` است و هرگز خودکار تکرار نمی‌شود.

## ۴. خطاهای درخواست و قرارداد

| کد | دسته | معنا | Retryable | `details` الزامی | رفتار صدا زننده |
|---|---|---|---|---|---|
| `invalid_input` | `request` | ورودی با Schema نمی‌خواند | نه | `field_path`، `schema_id` | اصلاح ورودی |
| `capability_not_found` | `contract` | Capability ثبت نشده است | نه | `capability_id` | بررسی Catalog |
| `capability_version_unsupported` | `contract` | Major درخواستی پشتیبانی نمی‌شود | نه | `capability_id`، `requested_major`، `supported_majors` | ارتقا یا انتخاب نسخه دیگر |
| `protocol_version_unsupported` | `contract` | نسخه Protocol در Handshake رد شد | نه | `offered_versions`، `supported_versions` | ارتقای Tool یا Runtime |
| `frame_too_large` | `request` | پیام از سقف ۱۶ MiB گذشت | نه | `size_bytes`، `limit_bytes` | استفاده از Blob Handle |
| `invalid_manifest` | `contract` | Manifest با اسکیما یا قواعد ثبت نمی‌خواند | نه | `field_path`، `rule` | اصلاح Manifest و ثبت دوباره |
| `output_schema_invalid` | `contract` | خروجی Provider با Output Schema نمی‌خواند | فقط Idempotent/Keyed | `provider_id`، `field_path` | رد خروجی، ثبت در Health Provider |
| `blob_not_found` | `request` | Blob Handle وجود ندارد یا منقضی شده است | نه | `blob_id` | تولید دوباره Blob |
| `rate_limited` | `availability` | سقف نرخ صدا زننده یا Provider گذشت | بله | `limit`، `window_ms`، `retry_after_ms` | انتظار تا `retry_after_ms` |
| `registry_conflict` | `contract` | شناسه یا نسخه با ثبت موجود تعارض دارد | نه | `capability_id`، `existing_version`، `incoming_version` | حل تعارض توسط کاربر |
| `cancelled` | `execution` | اجرا توسط صدا زننده لغو شد | نه | `cancelled_by`، `phase` | بدون تلاش خودکار |

## ۵. خطاهای Policy و امنیت

| کد | دسته | معنا | Retryable | `details` الزامی | رفتار صدا زننده |
|---|---|---|---|---|---|
| `policy_denied` | `policy` | Policy اجرا را رد کرد | نه | `policy_version`، `rule_id` | درخواست تغییر Policy از کاربر |
| `approval_denied` | `policy` | کاربر تأیید نکرد | نه | `approval_id` | توقف و ثبت در Audit |
| `approval_timeout` | `policy` | مهلت تأیید گذشت | نه | `approval_id`، `waited_ms` | درخواست دوباره فقط با اقدام کاربر |
| `path_not_granted` | `security` | مسیر خارج از Path Grant است | نه | `grant_id` | درخواست Grant جدید |
| `network_not_granted` | `security` | شبکه یا دامنه برای این Tool مجاز نیست | نه | `grant_id`، `host` | درخواست Grant جدید |
| `package_signature_invalid` | `security` | امضا یا Hash Package نامعتبر است | نه | `package_id`، `expected_hash` | رد قطعی و هشدار به کاربر |
| `update_signature_invalid` | `security` | امضا، توالی یا انقضای متادیتای Update نامعتبر است | نه | `sequence`، `reason` | رد Update و هشدار به کاربر |
| `secret_unavailable` | `security` | Secret لازم در Keychain نیست | نه | `secret_name`، `tool_id` | راهنمایی کاربر برای ثبت Secret |
| `keychain_locked` | `security` | Keychain سیستم‌عامل قفل است | بله | `backend` | درخواست بازکردن Keychain از کاربر، سپس تلاش دوباره |
| `sandbox_unavailable` | `security` | Sandbox لازم روی این سیستم‌عامل در دسترس نیست و Policy تنزل را نمی‌پذیرد | نه | `os`، `primitive` | توقف اجرا و نمایش دلیل در Doctor |

## ۶. خطاهای Provider و اجرا

Deadline پیش‌فرض فراخوانی ۶۰ ثانیه است و انتظار Approval در آن شمرده نمی‌شود.

| کد | دسته | معنا | Retryable | `details` الزامی | رفتار صدا زننده |
|---|---|---|---|---|---|
| `daemon_not_running` | `availability` | Daemon در دسترس نیست و درخواست اجرا نشده است | بله | `socket_path` | راه‌اندازی Daemon و تلاش دوباره |
| `ipc_disconnected` | `availability` | اتصال IPC پیش از ارسال درخواست یا حین آن قطع شد | فقط Idempotent/Keyed | `phase` (`before_send`/`in_flight`) | اگر `in_flight` و غیر Idempotent است، `outcome_unknown` گزارش می‌شود |
| `provider_unavailable` | `availability` | Provider در دسترس نیست و اجرا شروع نشده است | بله | `provider_id` | Resolver Provider جایگزین می‌گیرد |
| `provider_degraded` | `availability` | Health Provider در حالت `Degraded` است و Resolver آن را رد کرده است | بله | `provider_id`، `health` | انتخاب جایگزین |
| `provider_crashed` | `execution` | Process حین اجرا Crash کرد | فقط Idempotent/Keyed | `provider_id`، `exit_code` | Restart با Backoff؛ برای غیر Idempotent، `outcome_unknown` |
| `provider_timeout` | `execution` | پاسخ Provider در Deadline نیامد | فقط Idempotent/Keyed | `provider_id`، `deadline_ms` | لغو و ثبت در Health؛ برای غیر Idempotent، `outcome_unknown` |
| `deadline_exceeded` | `execution` | Deadline ۶۰ ثانیه‌ای پیش از شروع یا حین اجرا گذشت | فقط Idempotent/Keyed | `deadline_ms`، `phase` | تلاش دوباره فقط طبق شرط Idempotency |
| `circuit_open` | `availability` | Circuit Breaker باز است و اجرا شروع نشده است | بله | `provider_id`، `retry_after_ms` | انتظار تا پایان دوره خنک‌شدن |
| `resource_limit_exceeded` | `execution` | سقف CPU یا حافظه یا زمان Tool گذشت | نه | `resource`، `limit`، `observed` | گزارش به کاربر و ثبت در ژورنال |
| `tool_error` | `execution` | خود Tool خطای دامنه برگرداند | وابسته | `tool_code`، `provider_id` | نمایش خطای Tool با کد خودش |
| `non_idempotent_retry_blocked` | `execution` | تلاش دوباره اجرای غیر Idempotent ممنوع است | نه | `execution_id` | تصمیم دستی کاربر |
| `outcome_unknown` | `execution` | Intent ثبت شده ولی Outcome معلوم نیست؛ اثر جانبی ممکن است انجام شده باشد | نه | `execution_id`، `intent_at` | بررسی دستی و Reconcile؛ هرگز تلاش خودکار |

## ۷. خطاهای Agent، Delegation و مدل

Agent ثبت‌شده Provider قابلیت `agent.run` است و مدل‌ها قابلیت‌های `llm.*`
(`llm.chat`، `llm.embed`، `llm.vision`، `llm.transcribe`) با چند Provider هستند؛
خطای آن‌ها از همین کاتالوگ می‌آید و دسته تازه‌ای ساخته نمی‌شود. نبودن کلید API
مدل همان `secret_unavailable` بخش ۵ است (`tool_id` برابر شناسه Provider مدل) و
کلید هرگز وارد Context یا `details` نمی‌شود. رد شدن Delegation پیش از ساخته‌شدن
Sub-Run رخ می‌دهد، Sub-Run ساخته نمی‌شود و رویداد رد روی اجرای والد در ژورنال
ثبت می‌شود؛ Agent والد می‌تواند با همان خطا به‌عنوان داده دوباره برنامه‌ریزی کند.

| کد | دسته | معنا | Retryable | `details` الزامی | رفتار صدا زننده |
|---|---|---|---|---|---|
| `agent_unavailable` | `availability` | Agent ثبت‌شده در دسترس نیست و Run شروع نشده است (Provider پایین است، Health رد شده یا Circuit باز است) | بله | `agent_id`، `role` (`main`/`sub`/`direct`)، `retry_after_ms` | درخواست کاربر به Agent اصلی صف می‌شود یا با همین خطای ساخت‌یافته شکست می‌خورد؛ اگر Fallback تعیین‌شده باشد Run تازه زیر همان Agent ساخته می‌شود؛ Schedule و Workflow قطعی بی‌اثر می‌مانند |
| `main_agent_not_designated` | `availability` | درخواست به Agent اصلی مسیریابی شده ولی هیچ Agent اصلی تعیین نشده است (`main_agent_id` خالی است) | نه | `trigger` (`user`/`schedule`/`event`/`workflow`) | اجرای قطعی مستقیم ادامه می‌یابد؛ از کاربر خواسته می‌شود Agent اصلی تعیین کند؛ تلاش خودکار تا تعیین کاربر ممنوع است |
| `delegation_cycle` | `policy` | Agent مقصد Delegation همین حالا در زنجیره Principal هست و چرخه ساخته می‌شود | نه | `agent_id`، `principal_chain` (فقط شناسه‌ها)، `depth` | Delegation رد می‌شود و Sub-Run ساخته نمی‌شود؛ Agent والد کار را خودش انجام می‌دهد یا نتیجه جزئی برمی‌گرداند |
| `delegation_depth_exceeded` | `policy` | عمق Delegation از سقف ۳ گذشت | نه | `agent_id`، `depth`، `max_depth` | Delegation رد می‌شود؛ Agent در عمیق‌ترین سطح کار را خودش انجام می‌دهد یا به والد برمی‌گرداند |
| `budget_exceeded` | `policy` | سقف Budget اجرا (Token یا هزینه یا گام یا زمان یا Delegation موازی) تمام شد و Run متوقف شد | نه | `agent_id`، `budget_kind` (`tokens`/`cost`/`steps`/`time`/`parallel_delegations`)، `limit`، `observed`، `unit` | Run در حالت `stopped` با دلیل `budget_exceeded` بسته می‌شود و نتیجه جزئی و Artifactها حفظ می‌شوند؛ پس از سقف هیچ فراخوانی `llm.*` یا Tool یا Delegation تازه‌ای نیست؛ بالا بردن سقف فقط با اقدام کاربر است |
| `model_unavailable` | `availability` | هیچ Provider مدل سازگار با Traitهای اعلام‌شده (Context، Modality، هزینه، تأخیر، Locality/Privacy Class) در دسترس نیست، یا Provider منتخب پیش از Dispatch یا حین آن از دسترس خارج شد | فقط Idempotent/Keyed | `capability_id`، `provider_id`، `phase` (`before_dispatch`/`in_flight`)، `locality` | پیش از Dispatch، Router به Provider سازگار بعدی می‌رود و انتخاب و دلیل در ژورنال ثبت می‌شود؛ Pin محلی (`local-only`) هرگز به Cloud نمی‌رود؛ حین اجرا فقط برای فراخوانی Idempotent یا Keyed تلاش دوباره هست تا هزینه دوبار شمرده نشود |

- سقف Budget فرعی (Sub-Budget) از Budget والد بریده می‌شود؛ تمام‌شدن آن
  `budget_exceeded` روی همان Sub-Run است و هرگز Budget والد یا زنجیره را
  نمی‌شکند و بخش مصرف‌نشده به والد برمی‌گردد؛
- خطای حین اجرای Agent پس از ثبت Intent و نامعلوم‌بودن اثر جانبی، همان
  `outcome_unknown` بخش ۶ است، نه `agent_unavailable`؛
- هیچ‌کدام از این کدها مجوز دورزدن Policy نیستند: Agent اصلی نمی‌تواند خودش یا
  دیگری را Agent اصلی کند، Policy را عوض کند یا اقدام خودش را تأیید کند و
  تلاشش `policy_denied` با Audit است.

## ۸. خطاهای Event، Workflow و ذخیره‌سازی

| کد | دسته | معنا | Retryable | `details` الزامی | رفتار صدا زننده |
|---|---|---|---|---|---|
| `event_queue_full` | `event` | صف Durable پر است | بله | `subscriber_id`، `depth`، `limit` | هشدار کاربر؛ Publisher مسدود نمی‌شود |
| `event_dead_lettered` | `event` | رویداد پس از سقف تلاش به Dead-Letter رفت | نه | `event_id`، `subscriber_id`، `attempts` | بررسی دستی از ژورنال |
| `subscriber_offset_invalid` | `event` | Offset ذخیره‌شده با ژورنال نمی‌خواند | نه | `subscriber_id`، `offset` | بازپخش از آخرین نقطه معتبر |
| `offset_expired` | `event` | Offset از افق نگهداری ژورنال قدیمی‌تر است و بازپخش کامل ممکن نیست | نه | `subscriber_id`، `offset`، `oldest_available` | اعلام Gap صریح و شروع از `oldest_available` با تأیید Subscriber |
| `workflow_step_failed` | `workflow` | گام Workflow شکست خورد | وابسته | `workflow_run_id`، `step_id`، `cause_code` | Compensation یا توقف طبق تعریف |
| `join_quorum_not_met` | `workflow` | حد نصاب Join برآورده نشد | نه | `workflow_run_id`، `step_id`، `needed`، `got` | مسیر شکست تعریف‌شده در Workflow |
| `store_unavailable` | `storage` | SQLite در دسترس نیست | بله | `store` | توقف امن Daemon و هشدار |
| `store_locked` | `storage` | دیتابیس پس از `busy_timeout` هنوز قفل است | بله | `store`، `retry_after_ms` | تلاش دوباره با Backoff |
| `store_corrupt` | `storage` | بررسی صحت SQLite یا Hash رکورد شکست خورد | نه | `store`، `check` | توقف نوشتن، هشدار فوری، Restore از Backup |
| `audit_write_failed` | `storage` | نوشتن Audit پیش از اجرای حساس شکست خورد | نه | `store`، `cause_code` | Fail-Closed: اجرا انجام نمی‌شود |
| `migration_failed` | `storage` | Migration شکست خورد | نه | `from_version`، `to_version` | بازگشت به Backup پیش از Migration |
| `disk_full` | `storage` | فضای دیسک کافی نیست | نه | `path_kind`، `free_bytes` | توقف نوشتن ژورنال و هشدار فوری |
| `backup_failed` | `storage` | Backup کامل نشد | بله | `stage` | تلاش دوباره و ثبت در Audit |
| `restore_integrity_failed` | `storage` | صحت Backup در Restore تأیید نشد | نه | `backup_id`، `check` | رد Restore و حفظ داده فعلی |
| `internal_error` | `system` | خطای پیش‌بینی‌نشده Runtime | نه | `component` | گزارش با Correlation ID |

## ۹. وضعیت و رویداد، نه خطا

این سه مورد در پاکت خطا نمی‌آیند، کد خروج شکست نمی‌سازند و در ژورنال به‌صورت
وضعیت اجرا یا رویداد ثبت می‌شوند:

| کد وضعیت/رویداد | کجا دیده می‌شود | رفتار |
|---|---|---|
| `approval_required` | وضعیت اجرای `AwaitingApproval` و رویداد درخواست تأیید | نمایش Approval و انتظار؛ انتظار در Deadline ۶۰ ثانیه‌ای شمرده نمی‌شود |
| `workflow_version_pinned` | رویداد اطلاع‌رسانی روی اجرای Workflow | اتمام اجرا با همان نسخه Graph قفل‌شده |
| `schedule_missed` | رویداد Scheduler با `occurrence_id` | اعمال سیاست Missed-Run ثبت‌شده (`skip`/`run_once`/`run_all_capped`) |

## ۱۰. نگاشت کد خروج CLI

| کد خروج | کدها |
|---|---|
| 0 | موفقیت؛ همچنین وضعیت‌های بخش ۹ وقتی CLI منتظر می‌ماند |
| 1 | `internal_error`، `tool_error` بدون نگاشت خاص |
| 2 | `invalid_input`، `invalid_manifest`، `capability_not_found`، `capability_version_unsupported`، `protocol_version_unsupported`، `frame_too_large`، `blob_not_found`، `registry_conflict`، `output_schema_invalid` |
| 3 | `policy_denied`، `approval_denied`، `path_not_granted`، `network_not_granted`، `sandbox_unavailable`، `delegation_cycle`، `delegation_depth_exceeded`، `budget_exceeded` |
| 4 | `approval_timeout`؛ و `approval_required` فقط با پرچم `--no-wait` |
| 5 | `daemon_not_running`، `ipc_disconnected`، `provider_unavailable`، `provider_degraded`، `circuit_open`، `rate_limited`، `store_locked`، `store_unavailable`، `keychain_locked`، `agent_unavailable`، `main_agent_not_designated`، `model_unavailable` |
| 6 | `deadline_exceeded`، `provider_timeout`، `provider_crashed`، `resource_limit_exceeded` |
| 7 | `package_signature_invalid`، `update_signature_invalid`، `secret_unavailable` |
| 8 | `store_corrupt`، `audit_write_failed`، `disk_full`، `migration_failed`، `backup_failed`، `restore_integrity_failed` |
| 9 | `outcome_unknown`، `non_idempotent_retry_blocked` (نیازمند تصمیم دستی) |
| 10 | `workflow_step_failed`، `join_quorum_not_met`، `event_queue_full`، `event_dead_lettered`، `subscriber_offset_invalid`، `offset_expired` |
| 130 | `cancelled` با SIGINT |

## ۱۱. نگاشت MCP

خطای پروتکل MCP خطای JSON-RPC است؛ خطای اجرای Tool نتیجه موفق JSON-RPC با
`isError: true` است. در هر دو جهت، کد Veytron در `data.veytron_code` (خطای
JSON-RPC) یا در محتوای ساخت‌یافته نتیجه (`isError`) حفظ می‌شود.

| سمت MCP | کد JSON-RPC / شکل | کد Veytron |
|---|---|---|
| Parse error | `-32700` | `invalid_input` |
| Invalid Request | `-32600` | `invalid_input` |
| Method not found | `-32601` | `capability_not_found` |
| Invalid params | `-32602` | `invalid_input` |
| Internal error | `-32603` | `internal_error` یا `provider_unavailable` طبق `data` |
| خطای اجرای Tool | نتیجه با `isError: true` | `tool_error` با حفظ کد اصلی در `details.tool_code` |
| خروجی نامعتبر Tool | نتیجه با `isError: true` | `output_schema_invalid` |
| Timeout و Cancel | اعلان Cancel و بستن درخواست | `provider_timeout` / `cancelled` با همان معنای بومی |
| رد Sampling یا Elicitation به دلیل Policy | خطای JSON-RPC با `data.veytron_code` | `policy_denied` |
| Sampling از راه `llm.*` و هیچ Provider مدلی در دسترس نیست | خطای JSON-RPC با `data.veytron_code` | `model_unavailable` با همان `phase` و شرط Idempotency بخش ۷ |
| خطای اجرای `agent.run` یا Delegation یا Budget | نتیجه با `isError: true` | `agent_unavailable` / `delegation_cycle` / `delegation_depth_exceeded` / `budget_exceeded` با حفظ کد در محتوای ساخت‌یافته |

در جهت معکوس (Veytron به‌عنوان MCP Server)، خطاهای Policy و اجرا و Agent و
Delegation و Budget و مدل با `isError: true` برمی‌گردند، نه خطای پروتکل؛ فقط
`capability_not_found` و `invalid_input` به ترتیب `-32601` و `-32602` می‌شوند. هیچ خطای MCP بدون نگاشت
به کاربر نشان داده نمی‌شود.

## ۱۲. قواعد Retry

1. فقط خطای حل‌شده با `retryable: true` تلاش دوباره خودکار دارد؛
2. Backoff نمایی با Jitter و سقف تلاش مشخص است و `retry_after_ms` کف انتظار است؛
3. اجرای `non_idempotent` هرگز خودکار تکرار نمی‌شود؛
4. اجرای `keyed` با همان Idempotency Key تکرار می‌شود؛
5. هر تلاش `execution_id` تازه و همان `correlation_id` را دارد و در ژورنال ثبت می‌شود؛
6. `outcome_unknown` فقط با Reconcile دستی یا بررسی وضعیت مقصد بسته می‌شود؛
7. `budget_exceeded` و `delegation_cycle` و `delegation_depth_exceeded` و
   `main_agent_not_designated` هرگز خودکار تکرار نمی‌شوند؛ تکرار آن‌ها نیازمند
   تغییر کاربر (سقف، زنجیره یا تعیین Agent اصلی) و Run تازه است.

## ۱۳. افزودن کد خطای جدید و تولید تایپ‌ها

1. کد جدید اول در همین کاتالوگ با دسته، شرط Retry، `details` و رفتار صدا زننده ثبت می‌شود؛
2. تایپ‌های خطا در Rust (Enum کدها، دسته، نگاشت کد خروج CLI و نگاشت MCP) از
   تعریف ساخت‌یافته همین کاتالوگ Generate می‌شوند؛ ویرایش دستی Enum ممنوع است و
   تست برابری سند و کد در CI هر واگرایی را شکست می‌دهد؛
3. تست نگاشت و تست رفتار Retry آن نوشته می‌شود؛
4. کد موجود هرگز حذف یا بازتعریف نمی‌شود؛ منسوخ شدن آن با نشانه مشخص می‌شود؛
5. پیام انسانی می‌تواند بهتر شود و ترجمه شود، ولی کد و معنا ثابت می‌مانند.

## اسناد مرتبط

- [ماشین‌های حالت](state-machines.md)
- [چک‌لیست پذیرش](acceptance-checklist.md)
- [مشاهده‌پذیری و عملکرد](../08-engineering/observability-and-performance.md)
- [ADR 0002: لایه اجرای MCP](../09-adr/0002-mcp-native-execution-layer.md)
- [ADR 0003: Policy و Audit](../09-adr/0003-policy-and-audit.md)
- [ADR 0011: Agent اصلی تعیین‌شده توسط کاربر و مدل‌ها به‌عنوان قابلیت](../09-adr/0011-main-agent-and-model-capabilities.md)
