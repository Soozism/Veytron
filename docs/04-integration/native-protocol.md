# پروتکل بومی Veytron

**هدف این سند:** تعریف سیم‌پروتکل واحد بین Runtime و Providerهای بومی Long-lived و Event‌محور — Tool، Agent خارجی (Provider قابلیت `agent.run`) و Provider مدل (`llm.*`) — شامل Framing، Handshake، زمینه Delegation و Stream.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. دامنه کاربرد

پروتکل بومی فقط برای Providerهایی است که MCP پوشش نمی‌دهد: فرایند Long-lived،
تولیدکننده Event، یا نیازمند Stream دوطرفه. Tool صرفاً Invocation‌محور باید از
MCP بیاید و پروتکل بومی برای آن ساخته نمی‌شود. این تنها Transport بومی است؛
NATS و Event Bus خارجی در MVP وجود ندارند و Event Bus داخلی Runtime است.

سه نوع Provider بومی روی همین پروتکل می‌نشینند و هیچ‌کدام Transport یا مسیر
اجرای جدا ندارند:

| نوع Provider | Capability اعلامی | نمونه |
|---|---|---|
| Tool بومی | Capabilityهای اختصاصی خودش | Tool Long-lived یا Event‌محور |
| Agent خارجی | `agent.run` | فرایند Agent ثبت‌شده کاربر؛ ورودی Task و ارجاع Context، خروجی Result و Artifact |
| Provider مدل | یک یا چند Capability از `llm.chat` و `llm.embed` و `llm.vision` و `llm.transcribe` | مدل محلی یا آداپتور مدل بیرونی |

Agent داخلی (Built-in Agent Loop) فرایند جدا نیست و این پروتکل را ندارد، ولی
همان قرارداد `agent.run` و همان زمینه Delegation را در داخل Runtime رعایت
می‌کند. Agent اصلی هم امتیاز پروتکلی ندارد: اگر فرایند خارجی باشد، دقیقاً مثل
هر Agent دیگری Provider `agent.run` است و تعیین آن به‌عنوان Agent اصلی فقط
رکورد `main_agent_id` در Runtime است، نه فیلد یا حق ویژه روی سیم.

- Transport محلی: Unix Domain Socket در Linux/macOS و Named Pipe با ACL در Windows.
  Listener را Runtime می‌سازد، در پوشه داده با مجوز ۰۷۰۰ یا ACL کاربر جاری، با نام
  تصادفی per-instance؛ ساخت آن اتمیک است و مسیر کهنه پیش از ساخت بررسی می‌شود تا
  برنامه هم‌کاربر سوکت را از پیش اشغال و Daemon را جعل نکند.
- یک اتصال به ازای هر Provider Instance؛ Multiplexing روی همان اتصال با `request_id`.
- ACL به‌تنهایی احراز همتا نیست: هر Instance یک توکن یک‌بارمصرف ۲۵۶‌بیتی دارد که
  از Pipe یا FD ناشناس ارثی به فرایند فرزند می‌رسد، هرگز از Environment یا Command
  Line. پیش از احراز، سقف Frame فقط ۶۴ KiB و مهلت احراز ۵ ثانیه است تا تخصیص
  حافظه پیش از احراز سطح DoS نسازد. ریسک باقی‌مانده هم‌کاربر صریح است: بدافزار با
  همان کاربر سیستم‌عامل بیرون از مدل تهدید MVP است و این سند خلافش را ادعا نمی‌کند.

## ۲. Framing

| فیلد | اندازه | توضیح |
|---|---|---|
| Length | ۴ بایت، Big-Endian | طول Payload بر حسب بایت |
| Payload | متغیر | یک شیء JSON با کدگذاری UTF-8 |

- سقف Frame برابر ۱۶ MiB است. Length نامعتبر یا بزرگ‌تر از سقف و JSON خراب یعنی
  مرز پیام بعدی قابل بازیابی نیست: اتصال فوری بسته، Provider `failed` و رویداد
  Audit ثبت می‌شود. نوع پیام ناشناخته با Frame معتبر برعکس است: خطای صریح
  `protocol_error` برمی‌گردد و اتصال باز می‌ماند.
- هر Frame دقیقاً یک پیام است؛ تخصیص بافر فقط بعد از بررسی Length انجام می‌شود.
- داده باینری داخل JSON نمی‌آید؛ از Blob Handle استفاده می‌شود (سند Storage).
- فشرده‌سازی در نسخه ۱ وجود ندارد.

## ۳. Envelope پیام

همه پیام‌ها این Envelope را دارند:

| فیلد | نوع | الزامی | توضیح |
|---|---|---|---|
| `type` | string | بله | نوع پیام از جدول بخش ۴ |
| `message_id` | string (UUIDv7) | بله، همه پیام‌ها | یکتای هر پیام در اتصال |
| `request_id` | string (UUIDv7) | درخواست و پاسخ و Stream آن | همبستگی Invocation |
| `in_reply_to` | string | پاسخ‌ها | `message_id` درخواست متناظر |
| `stream_id` | string | پیام‌های Stream | مالک Stream همان Invocation است |
| `event_id` | string (UUIDv7) | پیام `event` | یکتای پایدار و الزامی رویداد |
| `correlation_id` | string | بله | زنجیره اجرا از صدا زننده تا Provider |
| `timeout_ms` | integer | Invocation | مهلت نسبی؛ مبنای واقعی Deadline |
| `deadline_unix_ms` | integer | Invocation | نمایش و ژورنال؛ مبنای تصمیم نیست |
| `delegation` | object | فقط `invoke` و `capability_request` | زمینه Delegation صادرشده از Runtime؛ بخش ۳٫۱ |
| `payload` | object | بله | بدنه اختصاصی هر نوع پیام |

### ۳٫۱ زمینه Delegation در Envelope

هر `invoke`ای که از یک Agent می‌آید — و هر `invoke` روی `agent.run` — فیلد
`delegation` دارد. این فیلد را فقط Runtime می‌سازد؛ ادعای Provider درباره
هویت یا بودجه خودش هرگز پذیرفته نمی‌شود:

| فیلد | توضیح |
|---|---|
| `principal_chain` | فهرست مرتب Principalها از کاربر تا صدا زننده فعلی، هر کدام با `kind` (`user` یا `agent` یا `workflow-run` یا `tool`) و `id` و `run_id`؛ مثل `user -> main agent -> sub-agent` |
| `depth` | عمق Delegation فعلی؛ سقف سراسری ۳ و سقف Manifest هر Agent هر کدام کمتر بود |
| `budget_token` | توکن مات (Opaque) Sub-Budget صادرشده از Runtime برای همین Delegation؛ بخش زیر |
| `parent_request_id` | `request_id` فراخوانی `agent.run` والد، اگر این فراخوانی از داخل یک Agent Run آمده باشد |

- `budget_token` سند خرج‌کردن از Sub-Budget بریده‌شده از بودجه والد است
  (Token و هزینه و گام و زمان) و به همین Agent، همین Provider Instance،
  همین `correlation_id` و همین مجموعه Capability مجاز (اشتراک Policy والد و
  Manifest فرزند، هرگز گشادتر) گره خورده است. غیرقابل انتقال است، با پایان
  یا لغو Agent Run باطل می‌شود، پس از آن Replayاش رد می‌شود و Provider
  نمی‌تواند با دست‌کاری آن سقف را بالا ببرد؛ Runtime سقف واقعی را خودش نگه
  می‌دارد و توکن فقط ارجاع احرازشده به آن است، نه خود بودجه.
- زنجیره Principal برای حسابرسی و Policy است، نه برای اعتماد به Provider:
  Provider آن را فقط می‌خواند (مثلاً برای Log) و اگر در پاسخ یا درخواست
  برگشتی زنجیره دیگری ادعا کند، Runtime آن را نادیده می‌گیرد و زنجیره خودش
  را در ژورنال ثبت می‌کند. حلقه در زنجیره (Agentای که خودش یا جدّش را صدا
  بزند) پیش از ارسال با خطای `delegation_cycle` رد می‌شود و عمق بیش از سقف
  هم پیش از ارسال رد می‌شود؛ هیچ‌کدام به Provider نمی‌رسند.
- Secret و کلید مدل هرگز در Envelope یا `delegation` نمی‌آید؛ Provider مدل
  کلیدش را از کانال احرازشده Process Host می‌گیرد (سند Process Host) و
  Agent خارجی اصلاً کلید مدل نمی‌گیرد، چون فراخوانی مدلش از راه
  `capability_request` روی `llm.*` و زیر همان Sub-Budget انجام می‌شود.

برای هر نوع پیام، جدول Schema ماشینی فیلدهای الزامی و ممنوع را مشخص می‌کند و
همراه مثال معتبر و نامعتبر و Test Vector منتشر می‌شود تا پیاده‌سازی Rust و Python
واگرا نشوند. فیلد ناشناخته فقط در Namespace افزونه `ext.*` مجاز است؛ فیلد
امنیتی ناشناخته و فیلد الزامی غایب یعنی `protocol_error`. پاسخ تکراری یا پاسخ به
درخواست ناشناخته دور انداخته و در Log ثبت می‌شود. نسخه پروتکل در Envelope نیست؛
در Handshake مذاکره می‌شود.

## ۴. انواع پیام

| `type` | جهت | کاربرد |
|---|---|---|
| `hello` | Provider ← Runtime | آغاز Handshake |
| `hello_ack` | Runtime ← Provider | پذیرش و نسخه توافق‌شده |
| `describe` | Runtime ← Provider | درخواست Descriptorها |
| `describe_result` | Provider ← Runtime | فهرست Capability و Event و Traitها |
| `invoke` | Runtime ← Provider | اجرای Capability، از جمله `agent.run` و `llm.*` |
| `invoke_result` | Provider ← Runtime | نتیجه یا خطای Invocation |
| `invoke_progress` | Provider ← Runtime | پیشرفت، بدون نتیجه نهایی |
| `capability_request` | Runtime ← Agent | درخواست اجرای Capability از داخل یک `agent.run`؛ بخش ۶٫۱ |
| `capability_result` | Agent ← Runtime | نتیجه یا خطای `capability_request` |
| `cancel` | Runtime ← Tool | لغو Invocation یا Stream |
| `event` | Tool ← Runtime | انتشار Event |
| `event_ack` | Runtime ← Tool | تأیید ذخیره پایدار Event پس از Commit |
| `subscribe` / `unsubscribe` | Runtime ← Tool | اشتراک Eventهای Tool |
| `stream_open` | هر دو جهت | درخواست باز کردن Stream روی یک Invocation |
| `stream_accept` / `stream_reject` | گیرنده ← فرستنده | پذیرش یا رد Stream با دلیل |
| `stream_data` | هر دو جهت | قطعه داده Stream |
| `stream_credit` | گیرنده ← فرستنده | اعطای Credit برای Backpressure |
| `stream_close` | هر دو جهت | بستن Stream با دلیل |
| `health` / `health_result` | Runtime ← Tool و پاسخ | Probe سلامت |
| `shutdown` | Runtime ← Tool | توقف مرتب با مهلت Drain |
| `error` | هر دو جهت | خطای سطح پروتکل |

## ۵. Handshake و مذاکره نسخه

1. Runtime اتصال را باز می‌کند و `hello` می‌فرستد:
   `protocol_versions: ["1.0"]`، `runtime_version`، `instance_id`، `owner_id`،
   `device_id`، `provider_kind` مورد انتظار (`tool` یا `agent` یا
   `model-provider`)، شناسه ثبت‌شده مورد انتظار (`tool_id` یا `agent_id` یا
   `model_provider_id`) و یک `challenge` تصادفی. `hello` هیچ بودجه یا حق
   Delegationای نمی‌دهد؛ سقف‌های Manifest فقط سقف‌اند و Sub-Budget واقعی
   به ازای هر Delegation در Envelope می‌آید (بخش ۳٫۱).
2. Provider با `hello_ack` پاسخ می‌دهد: `protocol_version` انتخاب‌شده،
   شناسه خودش، `tool_version`، قابلیت‌های پروتکلی (از جمله Featureهای
   `agent.run` و `delegation.v1` و `capability_request` اگر پشتیبانی شوند)
   و اثبات توکن Instance به‌صورت HMAC روی `challenge`. شناسه اعلامی باید
   عیناً با شناسه ثبت‌شده در Manifest و مورد انتظار Runtime یکی باشد؛
   ناهماهنگی یعنی بستن اتصال، چون فرایند نمی‌تواند خود را Agent یا Provider
   مدل دیگری جا بزند. Runtime هم‌زمان PID همتا را بررسی می‌کند:
   `SO_PEERCRED` در Linux و PID کلاینت Named Pipe در Windows باید با PID
   فرایند ساخته‌شده یکی باشد. اثبات نامعتبر یعنی بستن اتصال و رویداد Audit.
3. نسخه مشترک وجود نداشته باشد: Runtime اتصال را می‌بندد، Provider
   `unavailable` با دلیل `protocol_unsupported` می‌شود و Retry خودکار ندارد.
4. Runtime با `describe` Descriptorها را می‌گیرد؛ اعتبارسنجی Schema و Side Effect
   و Idempotency در همین مرحله است. Descriptor نامعتبر یعنی رد کل Provider، نه بخشی از آن.
   Providerای که `agent.run` اعلام می‌کند باید Featureهای `delegation.v1` و
   `capability_request` را هم در Handshake توافق کرده باشد، وگرنه `agent.run`
   آن ثبت نمی‌شود. Provider مدل در `describe_result` Traitهایش را اعلام
   می‌کند (Context، Modality ورودی و خروجی، هزینه، رده تأخیر و
   Locality/Privacy Class)؛ Trait ادعای Provider است و مبنای مسیریابی قطعی
   و ثبت‌شده Runtime است، نه سند صورتحساب و نه جایگزین Policy.
5. فقط بعد از ثبت در Registry، Provider آماده Invocation و انتشار Event است.
   Event قبل از پایان Handshake دور ریخته و در Log ثبت می‌شود.

مهلت کل Handshake برابر ۱۰ ثانیه است. نسخه پروتکل Semver است: تغییر Minor
افزودن فیلد اختیاری است؛ تغییر Major یعنی مذاکره مجدد و پشتیبانی هم‌زمان حداکثر
دو Major در Runtime.

## ۶. Invocation

فیلدهای `payload` در `invoke`:

| فیلد | توضیح |
|---|---|
| `capability_id` و `capability_version` | نسخه دقیق انتخاب‌شده توسط Resolver |
| `input` | ورودی مطابق Input Schema |
| `idempotency_key` | برای Capability از نوع `keyed` الزامی است |
| `principal` و `trigger` | Principal احرازشده `user|agent|workflow-run|tool` و Trigger آن `manual|schedule|event` |
| `policy_decision_id` | ارجاع به تصمیم Policy ثبت‌شده در Audit |

برای `agent.run`، `input` شامل `task` و ارجاع‌های Context (`context_refs`،
نه کپی نامحدود داده) و `output` شامل `result` و ارجاع Artifactها
(`artifact_refs`) است؛ سقف اندازه و نوع هر دو در Descriptor است و محتوای
بزرگ از Blob Handle می‌گذرد. برای `llm.*`، `input` و `output` قرارداد همان
Capability است و `output` مصرف واقعی (Token ورودی و خروجی) را برمی‌گرداند تا
Runtime هزینه را به Principal Chain نسبت دهد؛ Provider مدل حق ندارد خودش
Capability دیگری صدا بزند.

### ۶٫۱ درخواست Capability از داخل Agent Run

Agent خارجی برای صدا زدن Tool یا Agent دیگر یا مدل، اتصال یا مسیر مستقیم
ندارد؛ `capability_request` می‌فرستد:

- Envelope درخواست باید `parent_request_id` همان `agent.run` در حال اجرا و
  همان `budget_token` صادرشده برای آن Delegation را داشته باشد؛ درخواست
  بدون آن‌ها، با توکن منقضی یا متعلق به Run دیگر، یا پس از پایان Run رد
  می‌شود.
- Runtime درخواست را مثل هر فراخوانی دیگری از نو ارزیابی می‌کند: Policy
  اشتراکی زنجیره Principal، مجموعه Capability مجاز Manifest Agent، عمق و
  حلقه Delegation، سقف Delegation موازی و Sub-Budget باقی‌مانده. Agent
  نمی‌تواند با این مسیر Policy را عوض کند، خودش یا دیگری را Agent اصلی کند،
  Workflow ثبت کند یا اقدام خودش را تأیید کند؛ چنین درخواستی Capability
  نیست و رد می‌شود.
- نتیجه با `capability_result` برمی‌گردد و هزینه و Token و گام آن از همان
  Sub-Budget کم و در ژورنال زیر همان Principal Chain و Correlation ID ثبت
  می‌شود. تمام شدن بودجه خطای `budget_exceeded`، نبود Agent مقصد
  `agent_unavailable` و نبود مدل سازگار `model_unavailable` است؛ هر سه
  ساخت‌یافته‌اند و Agent می‌تواند با آن‌ها نتیجه جزئی برگرداند، نه اینکه
  بی‌صدا به مسیر دیگری سقوط کند.

- `invoke_result` یا `output` دارد یا `error` با `kind` از کاتالوگ خطای Veytron؛
  هر دو با هم ممنوع است.
- ورودی و خروجی هر دو با Schema اعتبارسنجی می‌شوند؛ خروجی نامعتبر
  `invalid_output` است و Provider یک امتیاز Health از دست می‌دهد.
- `invoke_progress` حداکثر هر ۱۰۰ میلی‌ثانیه به ازای هر Invocation و با سقف
  تجمیعی تعداد و بایت برای هر Tool و کل Runtime؛ مازاد تجمیع (Coalesce) می‌شود،
  نه اینکه خطا بگیرد.
- Deadline با `timeout_ms` نسبی و ساعت Monotonic داخلی Runtime سنجیده می‌شود؛
  `deadline_unix_ms` فقط برای نمایش و ژورنال است تا پرش ساعت و خواب سیستم آن را
  بی‌معنا نکند. نتیجه پس از Deadline بی‌صدا دور انداخته نمی‌شود: وضعیت اجرا
  `outcome_unknown` ثبت می‌شود، چون اثر ممکن است انجام شده باشد.

## ۷. Cancellation

- `cancel` با `request_id` هدف فرستاده می‌شود؛ Tool باید ظرف ۲ ثانیه با
  `invoke_result` از نوع `cancelled` یا بستن Stream پاسخ دهد.
- بی‌پاسخی یک Invocation روی Instance مشترک Long-Lived هرگز به کشتن Process
  نمی‌رسد: همان درخواست قرنطینه و نتیجه دیررسش دور انداخته می‌شود تا اجراهای
  سالم دیگر و جریان Event قربانی نشوند. Restart کنترل‌شده با Drain بقیه فقط
  پس از لغوهای ناموفق تکراری یا نقض پروتکل است. کشتن فرایند فقط برای Instance
  اختصاصی همان Invocation مجاز است.
- لغو یک Invocation روی Streamهای همان Invocation هم اعمال می‌شود.
- لغو `agent.run` آبشاری است: Runtime همه `capability_request`های در حال
  اجرای آن Run و Delegationهای فرزندش را لغو و `budget_token` آن را باطل
  می‌کند؛ نتیجه دیررس فرزندها دور انداخته و وضعیتشان در ژورنال ثبت می‌شود.
- لغو قابل پس گرفتن نیست؛ نتیجه‌ای که بعد از لغو برسد فقط در Log ثبت می‌شود.

## ۸. Event

فیلدهای `payload` در `event`: `event_id` یکتای پایدار و الزامی، `event_type`،
`occurred_at` (RFC 3339 با منطقه زمانی)، `publisher_epoch`، `sequence` و `data`
مطابق Schema اعلامی در Descriptor.

- ترتیب فقط به ازای هر Publisher تضمین می‌شود (FIFO)؛ ترتیب سراسری وجود ندارد.
  `sequence` و Eventهای تأییدنشده روی دیسک Tool می‌مانند و بعد از Restart ادامه
  پیدا می‌کنند؛ اگر Tool نتواند، `publisher_epoch` جدید اعلام می‌کند و Runtime
  گپ را صریح گزارش می‌کند، نه اینکه Event جدید را تکراری تشخیص دهد.
- تحویل به Subscriber پایدار حداقل یک‌بار و به Subscriber گذرا حداکثر یک‌بار است.
  Offset به ازای (Subscriber، موضوع، Publisher) یا شماره سراسری ژورنال است و
  عبور از افق نگهداری خطای صریح `offset_expired` می‌دهد؛ برای Subscriber گذرا
  گپ در ترتیب صریح علامت می‌خورد.
- Runtime پس از Commit پایدار در ژورنال، `event_ack` با `event_id` و وضعیت
  `stored|duplicate|rejected` می‌فرستد؛ Tool تا ACK، Event را نگه می‌دارد و در
  اتصال مجدد دوباره می‌فرستد. حذف تکراری با `event_id` و پنجره نگهداری شناسه‌ها
  دست‌کم به اندازه افق نگهداری ژورنال است.
- نرخ انتشار سقف هم‌زمان تعداد و بایت دارد: پیش‌فرض هر Tool حداکثر ۱۰۰ Event و
  ۴ MiB در ثانیه و سقف تجمیعی کل Runtime؛ مازاد با `rate_limited` و
  `retry_after_ms` برگردانده می‌شود. انتشار Event مسیر پاسخ Capability را مسدود
  نمی‌کند و Backpressure به Publisher برنمی‌گردد؛ صف پایدار روی دیسک است.

## ۹. Stream و Backpressure

- Stream فقط روی Invocation باز می‌شود، `stream_id` یکتا دارد و با
  `stream_accept` یا `stream_reject` پاسخ می‌گیرد؛ باز کردن بدون پذیرش داده نمی‌فرستد.
- Backpressure اعتباری بر حسب **بایت** است، نه قطعه: پنجره آغازین هر Stream
  برابر ۱ MiB، سقف هر قطعه ۲۵۶ KiB، سقف حافظه در مسیر هر اتصال ۸ MiB و کل
  Runtime برابر ۶۴ MiB تا با بودجه RSS سازگار بماند.
- فرستنده بدون Credit حق ارسال ندارد؛ سرریز Credit یا ارسال بدون آن خطای
  پروتکل و بستن Stream است.
- بستن نیم‌طرفه مجاز است؛ `stream_close` دلیل دارد:
  `complete|cancelled|error|deadline` و `invoke_result` نهایی فقط بعد از بسته
  شدن همه Streamهای همان Invocation می‌آید.
- Capability با `streaming: server` فقط Stream خروجی و `bidirectional` هر دو جهت دارد؛
  جهت اعلام‌نشده رد می‌شود.

## ۱۰. Health و Shutdown

- `health` هر ۱۵ ثانیه با مهلت پاسخ ۵ ثانیه؛ پاسخ شامل `status: ok|degraded`
  و دلیل اختیاری است. هر پیام معتبر دیگر هم نشانه زنده بودن است و پیام Health
  نسبت به Invocation و Stream اولویت دارد تا Provider مشغول سالم کشته نشود.
- جدول زمانی دقیق: سه Probe بی‌پاسخ پیاپی یعنی ورود به `degraded`؛ اگر ۶۰ ثانیه
  پس از ورود به `degraded` هنوز پاسخی نیامده باشد، `failed` و ورود به چرخه Restart.
- `shutdown` مهلت Drain می‌دهد (پیش‌فرض ۱۰ ثانیه)؛ Tool کار جاری را تمام یا
  لغو می‌کند و خودش خارج می‌شود. بعد از مهلت، Process Host فرایند را می‌کشد.

## ۱۱. محدودیت‌های عددی

| مورد | سقف |
|---|---|
| اندازه Frame | ۱۶ MiB |
| Invocation هم‌زمان هر اتصال | ۶۴ |
| Stream هم‌زمان هر اتصال | ۳۲ |
| قطعه Stream | ۲۵۶ KiB؛ پنجره آغازین ۱ MiB بر حسب بایت |
| حافظه Stream در مسیر | ۸ MiB هر اتصال، ۶۴ MiB کل Runtime |
| نرخ Event هر Tool | ۱۰۰ عدد و ۴ MiB بر ثانیه |
| Frame پیش از احراز | ۶۴ KiB؛ مهلت احراز ۵ ثانیه |
| مهلت Handshake | ۱۰ ثانیه |
| مهلت پاسخ Cancel | ۲ ثانیه؛ بدون کشتن Instance مشترک |
| سربار فراخوانی محلی p95 | حداکثر ۵ میلی‌ثانیه |

## ۱۲. معیار پذیرش

- تست سازگاری پروتکل با یک Tool مرجع در Rust و یک Tool مرجع در Python پاس شود و
  از Schema ماشینی و Test Vector تولید شود.
- Fuzzing روی Decoder و Property Test روی Framing: Length جعلی، JSON عمیق،
  Unicode نامعتبر، پیام تکراری، Stream بدون Credit و Event Flood بدون Crash و
  بدون رشد نامحدود حافظه رد شوند.
- همتای بدون توکن معتبر یا با PID ناهمخوان پیش از هر پیام دیگری رد شود.
- لغو یک Invocation روی Instance مشترک، اجراهای سالم دیگر را نکشد.
- Event تکراری با `event_id` یکسان فقط یک بار به Subscriber پایدار برسد و ACK
  فقط بعد از Commit پایدار ارسال شود؛ تست قطع برق بین ذخیره و ACK.
- Backpressure ثابت کند که Subscriber کند حافظه Runtime را از سقف‌های بخش ۱۱ رد نمی‌کند.
- Agent خارجی با `hello_ack` دارای `agent_id` ناهماهنگ با Manifest رد شود و
  `agent.run` بدون توافق `delegation.v1` و `capability_request` ثبت نشود.
- جعل یا Replay `budget_token`، ادعای Principal Chain دیگر، Delegation
  حلقه‌ای و عمق بیش از ۳ پیش از رسیدن به Provider رد شوند و هزینه هر
  `capability_request` از Sub-Budget همان زنجیره کم شود؛ تست `budget_exceeded`
  و لغو آبشاری Agent Run.

## اسناد مرتبط

- [آداپتور MCP](mcp-adapter.md)
- [SDK توسعه‌دهنده Tool](sdk.md)
- [Process Host](process-host.md)
- [Storage](../05-data/storage.md)
