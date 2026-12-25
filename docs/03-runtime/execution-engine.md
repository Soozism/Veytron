# موتور اجرا (Execution Engine)

**هدف این سند:** تعریف مسیر یگانه اجرای Capability برای همه صدا زننده‌ها، پاکت درخواست و زنجیره Principal ‏(`principal_chain`)، Deadline و لغو، هم‌زمانی، ژورنال اجرا و بودجه عملکرد.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. اصل مسیر یگانه

MCP ابزارها را قابل صدا زدن می‌کند؛ Veytron آن‌ها را بدون Agent قابل اجرا، زمان‌بندی و ترکیب می‌کند.
برای این کار دقیقاً یک مسیر اجرا وجود دارد و هر Principal احرازشده (`user`، `agent`، `workflow-run`، `tool`) با هر منبع Trigger (`manual`، `schedule`، `event`) از آن عبور می‌کند. هیچ مسیر میان‌بر داخلی وجود ندارد؛
حتی Built-inها هم از همین خط لوله می‌گذرند تا Policy و Audit دور زده نشوند.

Agent اصلی (Main Agent) داخلی و ساخته‌شده در هسته وجود ندارد: کاربر چند Agent ثبت‌شده معرفی می‌کند و حداکثر یکی را به‌عنوان Agent اصلی تعیین می‌کند (`main_agent_id`). هر Agent ارائه‌دهنده Capability نوع `agent.run` است و مدل‌ها Capabilityهای فضای نام `llm.*` هستند؛ صدا زدن Agent اصلی، تفویض (Delegation) به Sub-Agent، صدا زدن مدل و صدا زدن Tool همگی از همین خط لوله می‌گذرند و هیچ‌کدام مسیر میان‌بر ندارند. نبودن یا در دسترس نبودن Agent اصلی اجرای قطعی (Deterministic) ‏Capability و Workflow بدون گام Agent را متوقف نمی‌کند؛ درخواست کاربر که مقصدش Agent اصلی است طبق تنظیم صف می‌شود یا با خطای ساخت‌یافته `agent_unavailable` رد می‌شود.

## ۲. خط لوله اجرا

| گام | کار | شکست ممکن |
|---|---|---|
| ۱. دریافت | احراز Principal از کانال ورود، ساخت یا راستی‌آزمایی `principal_chain`، ساخت `execution_id` و `correlation_id` | رد کانال احرازنشده، `delegation_cycle` |
| ۲. حل | انتخاب Provider با Resolver روی دو Snapshot نسخه‌دار | `incompatible_version`، `unavailable` |
| ۳. اعتبارسنجی ورودی | بررسی ورودی با Schema Offer انتخاب‌شده | `invalid_input` |
| ۴. Policy | تصمیم `allow` یا `ask` یا `deny` روی اشتراک (Intersection) Policyهای زنجیره و Grant تفویض و بودجه باقی‌مانده | `policy_denied`، `budget_exceeded` |
| ۵. تأیید | در صورت `ask`، درخواست از کاربر با سقف زمانی جدا از Deadline اجرا | رد یا Timeout یعنی عدم اجرا و بدون اثر جانبی جدید |
| ۶. ثبت قصد | رکورد Write-Ahead ‏`intent` در ژورنال با `synchronous = FULL` | شکست ثبت یعنی عدم اجرا |
| ۷. اجرا | ارسال به Host با Deadline و کلید Idempotency | خطاهای کاتالوگ Capability |
| ۸. اعتبارسنجی خروجی | بررسی خروجی با `output_schema` | خروجی نامعتبر یعنی `internal` منتسب به Provider |
| ۹. ثبت نتیجه | الحاق `outcome` به رکورد قصد؛ ابهام یعنی وضعیت `unknown` | — |
| ۱۰. پاسخ | برگرداندن خروجی یا خطای نرمال‌شده به صدا زننده | — |

در دسترس نبودن Agent مقصد `agent_unavailable` و در دسترس نبودن مدل انتخاب‌شده برای `llm.*` خطای `model_unavailable` است؛ هر دو پیش از ثبت قصد و بدون اثر جانبی جدید گزارش می‌شوند، مگر صف‌بندی صریح برای Agent اصلی تنظیم شده باشد. ترتیب گام‌ها ثابت است: حل پیش از اعتبارسنجی ورودی می‌آید چون Schema متعلق به Offer انتخاب‌شده است و Policy بعد از هر دو، چون تصمیم باید Provider و سطح اعتماد واقعی را بداند. Exactly-Once برای اثر خارجی وعده داده نمی‌شود؛ تضمین فقط برای گام `idempotent` و `keyed` است و نتیجه مبهم `unknown` گزارش می‌شود.

## ۳. پاکت درخواست

```text
ExecutionRequest {
  execution_id: UUID,
  correlation_id: UUID,          // زنجیره Workflow یا مکالمه Agent
  capability_id: string,
  major_version: integer,
  input: JSON,
  principal: { class: user|agent|workflow-run|tool, id: string },  // صدا زننده مستقیم، احرازشده
  principal_chain: [ { class: user|agent|workflow-run|tool, id: string,
                       role: origin|main|sub|caller } ],  // مثل user -> main -> sub -> tool
  delegation_grant_id: string?,  // برای هر حلقه تفویض Agent
  budget_id: string?,            // بودجه یا Sub-Budget حاکم بر این اجرا
  trigger: { source: manual|schedule|event, id: string? },
  owner_id: string,
  device_id: string,
  deadline_ms: integer,          // سقف مطلق؛ از timeout قرارداد بیشتر نمی‌شود
  idempotency_key: string?,      // برای keyed اجباری، Runtime می‌سازد
  parent_execution_id: UUID?     // برای صدا زدن تودرتو
}
```

- Principal را Runtime از کانال ورود احراز می‌کند، نه از ادعای درخواست: توکن Session ‏۲۵۶بیتی روی IPC با بررسی PID همتا، و برای صدا زدن تودرتو توکن والد امضاشده. Agent نمی‌تواند خودش را User جا بزند و تغییر Policy یا ثبت Workflow فقط از کانال User با احراز مجدد سیستم‌عامل ممکن است؛ جهش CLI غیرتعاملی (بدون TTY) رد می‌شود. ریسک باقی‌مانده Process هم‌کاربر با دسترسی به توکن Session صریح پذیرفته و در مدل تهدید ثبت است.
- `principal_chain` را Runtime می‌سازد و هر حلقه با توکن والد امضاشده به حلقه قبل گره می‌خورد؛ صدا زننده نمی‌تواند حلقه‌ای را حذف، جعل یا کوتاه کند تا Policy شل‌تر شود. نمونه متعارف `user -> main -> sub -> tool` است: کاربر درخواست را به Agent اصلی می‌دهد، او با Grant تفویض به Sub-Agent واگذار می‌کند و Sub-Agent ‏Tool را صدا می‌زند. برای Workflow زنجیره می‌تواند `workflow-run -> agent -> tool` باشد و Trigger و مالک تعریف جدا از زنجیره ثبت می‌شوند تا Workflow خودش را User جا نزند.
- عمق تفویض Agent حداکثر ۳ حلقه Agent است (Agent اصلی و حداکثر دو سطح Sub-Agent)؛ فراتر از آن پیش از اجرا رد می‌شود. تکرار هر `agent_id` در زنجیره چرخه تفویض است و با خطای `delegation_cycle` رد می‌شود، حتی اگر عمق هنوز به سقف نرسیده باشد.
- هر تفویض Sub-Budget مشخص دارد که از بودجه والد بریده می‌شود (Token، هزینه، گام و زمان)؛ مصرف هر اجرا از بودجه تمام حلقه‌های زنجیره کم می‌شود و اتمام هر کدام خطای `budget_exceeded` می‌دهد و اجرای تازه‌ای شروع نمی‌شود. جزئیات Grant و اشتراک Policy در سند Policy آمده است.
- عمق صدا زدن تودرتو عمومی حداکثر ۸ است؛ بیشتر از آن خطای `resource_exhausted` می‌دهد. سقف ۳ حلقه Agent سخت‌گیرانه‌تر و مستقل از این سقف است.
- ورودی و خروجی در ژورنال به‌صورت Hash و اندازه ثبت می‌شوند، نه متن کامل،
  مگر کاربر برای اشکال‌زدایی صریحاً فعال کرده باشد.

## ۴. Deadline و لغو

- Deadline پیش‌فرض اجرای هر Invocation برابر ۶۰ ثانیه و سقف آن `timeout_ms` قرارداد است؛ صدا زننده می‌تواند کمتر بخواهد، هرگز بیشتر. زمان انتظار تأیید (سقف ۱۲۰ ثانیه) جدا از Deadline اجراست و از آن کم نمی‌شود.
- Deadline در تمام مسیر منتشر می‌شود: موتور اجرا، Host و خود Tool آن را می‌بینند.
- لغو با `CancellationToken` و پیام لغو پروتکل برای همان `execution_id` اعمال می‌شود. کشتن درخت Process فقط برای Instance اختصاصی Invocation است؛ Process مشترک Long-Lived هرگز به خاطر لغو یک اجرا کشته نمی‌شود و پاسخ دیررس دور ریخته می‌شود.
- نتیجه لغو خطای `cancelled` است و در ژورنال با دلیل لغو ثبت می‌شود.
- کاری که پس از Deadline تمام شود نتیجه‌اش دور ریخته می‌شود و اثر جانبی احتمالی‌اش
  در ژورنال به‌عنوان «نتیجه نامشخص» علامت می‌خورد تا کاربر بتواند بررسی کند.

## ۵. Retry

| Idempotency | Retry خودکار | شرط |
|---|---|---|
| `idempotent` | بله | حداکثر ۲ بار، Backoff ‏۲۵۰ و ۱۰۰۰ میلی‌ثانیه با Jitter |
| `keyed` | بله | با همان کلید؛ حداکثر ۲ بار |
| `non_idempotent` | خیر | شکست به صدا زننده گزارش می‌شود |

خطاهای `delegation_cycle` و `budget_exceeded` هرگز خودکار Retry نمی‌شوند، چون تکرارشان همان نتیجه را می‌دهد یا هزینه تازه می‌سازد. `agent_unavailable` و `model_unavailable` فقط وقتی Retry یا Fallback می‌گیرند که صدا زننده یا کاربر صریحاً Agent یا مدل جایگزین تعیین کرده باشد و گام `idempotent` یا `keyed` باشد؛ جابه‌جایی بی‌صدا به مدل یا Agent دیگر ممنوع است و انتخاب نهایی در ژورنال ثبت می‌شود. Retry فقط برای خطاهای Retryable کاتالوگ است: `unavailable`، `timeout`، `rate_limited`
با رعایت `retry_after_ms` و `resource_exhausted`. خطای Policy و تأیید هرگز Retry نمی‌شود.
تأیید کاربر به Hash ‏`(capability, provider_id, input, grant_version, policy_version)` گره خورده است؛
Retry روی Provider دیگر یا با Grant و Policy تغییرکرده نیازمند تأیید تازه است.

## ۶. هم‌زمانی و صف

- سقف اجرای هم‌زمان کل Runtime: ۳۲؛ به ازای هر Provider: ۴، مگر Manifest کمتر گفته باشد.
- صف انتظار محدود است: ۲۵۶ درخواست؛ پر شدن صف یعنی خطای فوری `resource_exhausted`،
  نه انتظار بی‌پایان.
- اولویت صف: `user` بالاترین، بعد `workflow-run`، بعد Trigger ‏`schedule`، بعد `event` و `agent` پایین‌ترین است؛ Aging اولویت درخواست منتظر را هر ۱۰ ثانیه یک پله بالا می‌برد تا گرسنگی رخ ندهد. اولویت از مبدأ احرازشده زنجیره می‌آید و تفویض نمی‌تواند آن را بالا ببرد؛ درخواست کاربر به Agent اصلی اولویت کاربر را برای همان حلقه نگه می‌دارد، ولی Sub-Agent و Tool پایین‌تر از آن نمی‌توانند خود را هم‌اولویت کاربر کنند. سقف تفویض موازی هر Agent در Grant آن است و صف Agent اصلی محدود است؛ پر شدن آن `resource_exhausted` یا طبق تنظیم `agent_unavailable` می‌دهد، نه انتظار بی‌پایان.
- درخواستی که Deadlineاش در صف گذشته پیش از اجرا حذف و با `timeout` گزارش می‌شود، اجرا نمی‌شود.
- هیچ Lockای در طول `await` نگه داشته نمی‌شود و هر Tokio Task مالک و مسیر Shutdown مشخص دارد.
- دامنه خالص sync است و async فقط در لبه‌هاست: Host، پیام‌رسانی، Agent و Runtime API.

## ۷. ژورنال اجرا

هر اجرا یک رکورد ژورنال دارد: شناسه‌ها، صدا زننده مستقیم و `principal_chain` کامل
(مثل `user -> main -> sub -> tool`) با `correlation_id` و `parent_execution_id`،
`delegation_grant_id` و `budget_id` و مصرف بودجه هر حلقه، Capability و نسخه، Provider انتخاب‌شده،
`registry_version`، ورودی‌های امتیاز Resolver، تصمیم Policy و نتیجه تأیید، زمان‌های
شروع و پایان، وضعیت نهایی و `kind` خطا در صورت شکست. برای `llm.*` مدل و Provider انتخاب‌شده،
دلیل Routing و Token و هزینه هم ثبت می‌شود؛ برای `agent.run` شناسه Agent و اینکه Agent اصلی بوده یا Sub-Agent.

- ژورنال Append-Only و Tamper-Evident است، نه غیرقابل ویرایش: رکورد قصد پیش از اجرا و رکورد نتیجه پس از آن نوشته می‌شود و Crash میانه اجرا رکورد `intent` بدون `outcome` با وضعیت `unknown` به جا می‌گذارد.
- نگهداری پیش‌فرض ۹۰ روز و قابل تنظیم است؛ پاک‌سازی خودکار فقط رکوردهای قدیمی‌تر از سقف را حذف می‌کند.
- ژورنال مبنای بازسازی هر تصمیم است: «چرا این Provider انتخاب شد» و «چه کسی اجازه داد»
  باید فقط از ژورنال جواب داده شود.

## ۸. پروتکل بومی روی سیم

- یک پروتکل بومی وجود دارد: JSON با Framing طول‌دار؛ ۴ بایت Big-Endian طول، سقف Frame برابر 16 MiB.
- داده باینری بزرگ با Blob Handle و Hash محتوا می‌رود، نه داخل Frame.
- نسخه Protocol در Handshake مذاکره می‌شود؛ ناسازگاری یعنی Provider `unavailable`.
- Streamها Handle و Backpressure از نوع Credit-Based دارند.
- IPC محلی: Unix Socket در Linux و macOS و Named Pipe با ACL در Windows.
- NATS در MVP نیست؛ بعداً به‌صورت آداپتور Transport می‌آید و هرگز هویت معماری نیست.
- Event Bus داخلی است و با پروتکل Tool یکی نیست.

## ۹. بودجه عملکرد

| شاخص | سقف |
|---|---|
| سربار صدا زدن Capability روی IPC محلی | p95 حداکثر ۵ میلی‌ثانیه |
| حل Resolver با ۱۰۰ Provider | p95 حداکثر ۲ میلی‌ثانیه |
| تصمیم Policy | p95 حداکثر ۱ میلی‌ثانیه |
| حافظه Daemon در Idle | حداکثر ۶۰ مگابایت RSS |
| CPU در Idle | کمتر از ۰٫۵٪ |
| شروع سرد تا پذیرش درخواست | حداکثر ۳۰۰ میلی‌ثانیه |
| حجم باینری | حداکثر ۴۰ مگابایت |

پروفایل Raspberry Pi 4 با ۴ گیگابایت RAM و یک ماشین Windows مرجع، مبنای آستانه سخت بودجه‌ها هستند؛ در CI فقط Benchmark نسبی و تشخیص پسرفت آماری انجام می‌شود، چون Runner اشتراکی اندازه‌گیری مطلق قابل اتکا ندارد. CPU بی‌کاری یعنی درصد یک هسته در پنجره ۶۰ ثانیه و RAM یعنی RSS پس از گرم شدن.

## ۱۰. رفتار هنگام Shutdown

پذیرش درخواست جدید متوقف می‌شود، اجراهای جاری حداکثر ۱۵ ثانیه Drain می‌شوند،
باقی با `cancelled` و دلیل Shutdown تمام می‌شوند و ژورنال پیش از بستن SQLite کامل نوشته می‌شود.
درخواست رسیده در زمان Shutdown پاسخ `unavailable` می‌گیرد، آویزان نمی‌ماند.

## ۱۱. معیار پذیرش

- [ ] هر Principal از یک خط لوله عبور می‌کند و هیچ مسیر اجرای دومی در کد نیست (`execution_single_pipeline`).
- [ ] Agent نمی‌تواند Principal خودش را جعل کند (`execution_principal_not_forgeable`).
- [ ] لغو یک اجرا Process مشترک Long-Lived و اجراهای دیگر را نمی‌کشد (`execution_cancel_shared_instance`).
- [ ] Capability نوع `non_idempotent` پس از شکست هرگز خودکار Retry نمی‌شود.
- [ ] پر شدن صف خطای فوری `resource_exhausted` می‌دهد.
- [ ] هر اجرا از ژورنال قابل بازسازی است: Provider، امتیاز، تصمیم Policy و نتیجه.
- [ ] سربار IPC در تست p95 زیر ۵ میلی‌ثانیه می‌ماند.
- [ ] زنجیره `user -> main -> sub -> tool` در پاکت و ژورنال کامل و غیرقابل کوتاه‌کردن است و هر حلقه با `correlation_id` به هم وصل است (`execution_principal_chain`).
- [ ] تفویض بیش از ۳ حلقه Agent و تکرار Agent در زنجیره به‌ترتیب رد و با `delegation_cycle` گزارش می‌شود و هیچ‌کدام اثر جانبی نمی‌سازد.
- [ ] اتمام Sub-Budget خطای `budget_exceeded` و نبودن Agent اصلی یا مدل به‌ترتیب `agent_unavailable` و `model_unavailable` می‌دهد، در حالی که اجرای قطعی بدون Agent ادامه دارد.

## اسناد مرتبط

- [قرارداد Capability](../02-domain/capability-contract.md)
- [Registry، Catalog و Resolver](../02-domain/registry-catalog-resolver.md)
- [چرخه عمر و سلامت](../02-domain/lifecycle-and-health.md)
- [Policy، تأیید و Audit](policy-approval-audit.md)
- [Workflow](workflow.md)
