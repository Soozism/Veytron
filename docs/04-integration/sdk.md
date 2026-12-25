# SDK توسعه‌دهنده Tool و Agent و Provider مدل

**هدف این سند:** تعریف سطح عمومی SDK، Manifestهای Tool و Agent و Provider مدل (`llm.*`)، چرخه ساخت و انتشار و قواعد سازگاری برای توسعه‌دهندگان بیرونی.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. مسیرهای ساخت Provider

| مسیر | برای چه چیزی | ابزار |
|---|---|---|
| MCP Server | Tool Invocation‌محور، بدون Event و Stream | هر MCP SDK استاندارد |
| Tool بومی | Long-lived، تولیدکننده Event، Stream | SDK رسمی Veytron روی پروتکل بومی |
| Agent خارجی | Provider قابلیت `agent.run` به‌صورت فرایند جدا | SDK رسمی Veytron روی پروتکل بومی |
| Agent داخلی | Agent ثبت‌شده با Built-in Agent Loop Runtime، بدون کد فرایند | فقط Agent Manifest (بخش ۲٫۱) |
| Provider مدل | یک یا چند Capability از `llm.*` | SDK رسمی Veytron روی پروتکل بومی، یا آداپتور داخلی Runtime |

هیچ مسیری Agent اصلی نمی‌سازد: Agent اصلی فقط با تعیین کاربر از میان
Agentهای ثبت‌شده مشخص می‌شود و در هیچ Manifestای فیلد «اصلی بودن» وجود
ندارد.

SDK بومی اول Rust است و از روز اول Crate چهارم پروژه است (`veytron-sdk`، کنار
`veytron-core` و `veytron-runtime` و `veytron-cli`)، چون تنها مسیر مجاز Tool
خارجی است و نمی‌تواند به آینده موکول شود. SDK زبان‌های دیگر، از جمله Python، بعداً روی همان
پروتکل نسخه‌بندی‌شده ساخته می‌شوند و قرارداد متفاوتی تعریف نمی‌کنند.
SDK هرگز Registry، Executor، Policy یا Event Bus داخلی را expose نمی‌کند؛
تنها سطح عمومی آن قرارداد پروتکل بومی و Manifest است.

## ۲. Manifest

هر Tool بومی یک `veytron-tool.toml` دارد. فیلدهای الزامی:

| فیلد | توضیح |
|---|---|
| `id` | شناسه یکتا، حروف کوچک و نقطه و خط تیره، حداکثر ۶۴ نویسه |
| `name` و `version` | نام نمایشی و نسخه Semver Tool |
| `protocol` | نسخه پروتکل بومی، مثل `1.0` |
| `entrypoint` | مسیر اجرایی نسبت به ریشه Package؛ بدون `..` و مسیر مطلق و Symlink |
| `platform` | سه‌تایی پلتفرم هدف، مفسر و نسخه آن و قفل وابستگی‌ها |
| `capabilities` | فهرست Capabilityها با Schema و Side Effect و Idempotency |
| `events` | انواع Event تولیدی با Schema |
| `permissions` | Path Grant و Network Grant درخواستی |
| `secrets` | نام Secretهای لازم، بدون مقدار |
| `resources` | سقف CPU و حافظه و زمان اجرا درخواستی |
| `license` | مجوز Package؛ برای انتشار عمومی الزامی |

قواعد اعتبارسنجی:

- Capability بدون `side_effect` و `idempotency` رد می‌شود؛ پیش‌فرض حدسی وجود ندارد.
- Schema باید واحد مقادیر فیزیکی را صریح و SI اعلام کند؛ عدد بدون واحد برای
  کمیت فیزیکی رد می‌شود.
- Permission درخواستی سقف است، نه حق قطعی؛ کاربر هنگام نصب می‌تواند کمتر اعطا کند
  و Tool باید با Grant کمتر یا کار کند یا خطای روشن بدهد.
- Secret در Manifest فقط نام دارد؛ مقدار هرگز در Package نیست.
- قالب Package دقیق است: Manifest با Canonicalization مشخص، فایل امضای جدا
  (minisign) و فهرست Hash کل درخت Package شامل مفسر و وابستگی‌های اجرایی؛
  خود Manifest داخل مجموع امضاشده است تا Permission و Side Effect اعلامی قابل
  دست‌کاری پس از امضا نباشند. نصب و هر بار بارگذاری، امضا و Hash را بررسی می‌کند.
- استخراج آرشیو در Staging انجام می‌شود: ورودی مطلق و `..` و Symlink و Hardlink
  و نام رزروشده Windows و جریان جایگزین داده (ADS) رد می‌شوند و سقف اندازه و
  تعداد فایل در برابر Zip Bomb اعمال می‌شود؛ سپس Rename اتمیک به محل نصب.
- محل نصب فقط‌خواندنی و با ACL محدود است تا بررسی Hash و اجرا مسابقه TOCTOU
  نداشته باشند؛ برای اسکریپت، Hash مفسر و همه ماژول‌ها هم پوشش داده می‌شود.

### ۲٫۱ Agent Manifest

هر Agent ثبت‌شده یک `veytron-agent.toml` دارد؛ برای Agent داخلی همین Manifest
کل تعریف Agent است و برای Agent خارجی کنار Package فرایندش می‌نشیند و
`entrypoint` و `platform` و `resources` و `license` بخش ۲ را هم دارد.
فیلدهای الزامی:

| فیلد | توضیح |
|---|---|
| `id` | شناسه یکتا و پایدار Agent، با همان قواعد شناسه Tool؛ تغییر نام نمایشی آن را عوض نمی‌کند |
| `display_name` | نام نمایشی برای کاربر؛ مبنای هیچ تصمیم Policy نیست |
| `model_binding` | اتصال مدل: Capability `llm.chat` با قید Trait (مثل Local-only یا حداقل Context) یا Provider مدل Pin‌شده؛ هرگز Endpoint و کلید مدل نیست |
| `system_prompt_ref` | ارجاع به System Prompt: فایل داخل Package با Hash Pinning یا Prompt ثبت‌شده در Runtime؛ سقف طول دارد و Secret در آن ممنوع است |
| `allowed_capabilities` | مجموعه Capability مجاز Agent با نسخه Major دقیق، از جمله `agent.run` Agentهای دیگر و `llm.*`؛ سقف است، نه حق قطعی |
| `budget_caps` | سقف Token و هزینه و گام و زمان و Delegation موازی به ازای هر Run |
| `delegation` | حق Delegation: مجاز یا نه، حداکثر عمق (حداکثر ۳) و حداکثر Delegation موازی |

قواعد اعتبارسنجی:

- `allowed_capabilities` و `budget_caps` و `delegation` سقف‌اند: Policy
  کاربر و Sub-Budget والد می‌توانند کمتر کنند، هیچ‌کدام بیشتر نمی‌کنند و
  Policy مؤثر Sub-Agent اشتراک همه آن‌هاست. Agentای که `agent.run` در
  مجموعه مجازش نیست یا `delegation` آن خاموش است، نمی‌تواند Delegation کند،
  حتی اگر Agent اصلی باشد.
- `model_binding` نامعتبر یا Provider مدل Pin‌شده غایب یعنی Agent هنگام
  فراخوانی `model_unavailable` یا `agent_unavailable` می‌دهد، نه سقوط بی‌صدا
  به مدل دیگر؛ تغییر مدل یا System Prompt نسخه Manifest را بالا می‌برد و در
  Audit ثبت می‌شود، چون رفتار Agent عوض شده است.
- Manifest نمی‌تواند Agent را اصلی اعلام کند، Policy تغییر دهد، Workflow
  ثبت کند یا Approval بخواهد؛ فیلد ناشناخته امنیتی در `validate` رد می‌شود.
  Agent حداکثر می‌تواند پیش‌نویس Workflow پیشنهاد کند تا کاربر تأیید کند.
- System Prompt داده پیکربندی است، نه مرز امنیتی: هیچ جمله‌ای در آن Policy
  یا Budget یا Sandbox را شل نمی‌کند و SDK و Runtime هم چنین ادعایی نمی‌کنند.

### ۲٫۲ Manifest Provider مدل و Traitها

Provider مدل در Manifest خودش Capabilityهای `llm.*`ای را که عرضه می‌کند
(`llm.chat` و `llm.embed` و `llm.vision` و `llm.transcribe`) با Trait هر
کدام اعلام می‌کند:

| Trait | توضیح |
|---|---|
| `context_window` و `max_output_tokens` | سقف Context و خروجی، به Token |
| `modalities_in` و `modalities_out` | مثل `text` و `image` و `audio` |
| `cost` | هزینه اعلامی به ازای واحد (Token یا ثانیه یا تصویر) با واحد پول صریح |
| `latency_class` | رده تأخیر اعلامی: `interactive` یا `batch` |
| `locality` و `privacy_class` | `local` یا `cloud` و رده حریم خصوصی اعلامی، از جمله نگهداری داده نزد Provider |
| `streaming` و `tool_calling` | پشتیبانی از پاسخ جریانی و فراخوانی Tool در قرارداد `llm.chat` |
| `secrets` و `egress` | فقط نام Secretها و Endpointهای خروجی اعلامی؛ مقدار کلید هرگز در Manifest نیست |

- Trait ادعای Provider است، نه واقعیت تأییدشده: مبنای مسیریابی قطعی و
  ثبت‌شده Runtime و نمایش به کاربر است، ولی صورتحساب از مصرف واقعی برگشتی
  Provider و نرخ تأییدشده کاربر ساخته می‌شود و اختلاف مصرف با سقف Budget
  همچنان `budget_exceeded` می‌دهد. `locality: local` برای Provider ابری
  ادعای قابل جعل است و Pinning محلی فقط وقتی معنا دارد که فرایند واقعاً
  محلی و بدون Egress باشد (سند Process Host).
- تغییر Trait — به‌خصوص هزینه و Locality و Privacy Class — تغییر Descriptor
  است: Hash عوض می‌شود، رویداد `capability.changed` می‌آید و اگر مسیریابی
  یا هزینه Agentهای متصل عوض شود، تأیید دوباره کاربر می‌خواهد.

## ۳. سطح API در Rust

SDK سه بخش دارد و بیشتر از این ندارد:

| بخش | مسئولیت |
|---|---|
| `Tool` trait | پیاده‌سازی Capabilityها و انتشار Event |
| `Agent` trait | پیاده‌سازی `agent.run` برای Agent خارجی: گرفتن Task و ارجاع Context، برگرداندن Result و Artifact |
| `ModelProvider` trait | پیاده‌سازی یک یا چند Capability `llm.*` و برگرداندن مصرف واقعی |
| `Context` | `correlation_id`، Deadline، Cancellation Token، Logger، Blob Handle؛ برای Agent همچنین Principal Chain فقط‌خواندنی و نمای Budget باقی‌مانده |
| `CapabilityClient` | تنها راه Agent برای صدا زدن Capability دیگر؛ روی `capability_request` پروتکل بومی و زیر Policy و Sub-Budget Runtime |
| `serve()` | Handshake، Framing، اعتبارسنجی Schema و چرخه عمر اتصال |

- توسعه‌دهنده Framing و Envelope را نمی‌بیند؛ `serve()` آن‌ها را مدیریت می‌کند.
  `budget_token` هم به کد Agent داده نمی‌شود: SDK آن را نگه می‌دارد و روی هر
  `capability_request` می‌گذارد تا Agent نتواند آن را ذخیره، منتقل یا Replay کند.
- خطای برگشتی از جنس کاتالوگ خطای Veytron است؛ Panic در Handler به خطای
  `tool_error` تبدیل و در Log ثبت می‌شود، اتصال نمی‌میرد.
- Cancellation از `Context` خوانده می‌شود و Handler طولانی موظف است آن را بررسی کند.
- SDK مرز امنیتی نیست: کد Tool در همان فرایند می‌تواند SDK را دور بزند و مستقیم
  Syscall بزند. SDK مسیرهای مجاز را در `Context` می‌دهد و خطای تصادفی را زود
  می‌گیرد، ولی Grant فقط با Sandbox سیستم‌عامل (سند Process Host) enforce
  می‌شود و در نبود آن، Grant اعلام و Policy است، نه محدودیت قطعی، و UI هم
  نباید آن را قطعی نشان دهد. Canonical کردن مسیر هم تجربه کاربری است، نه محصورسازی.
- Secret از `Context` و از کانال احرازشده پروتکل هنگام نیاز گرفته می‌شود، با عمر
  کوتاه و Zeroize پس از مصرف؛ در Environment و Command Line نیست. مسیر Legacy
  Environment فقط با ریسک صریح سند Config و Secret مجاز است.

## ۴. چرخه توسعه محلی

1. `veytron tool new <id>` اسکلت Tool با Manifest و یک Capability نمونه می‌سازد؛
   `veytron agent new <id>` اسکلت Agent Manifest می‌سازد.
2. `veytron tool validate` و `veytron agent validate` Manifest و Schema و
   Permission و سقف‌های Budget و Delegation را بدون اجرا بررسی می‌کنند.
3. `veytron tool dev` Tool را زیر Process Host محلی با همان محدودیت‌های تولید اجرا
   می‌کند. حالت Dev استثنای صریح Invariant امضاست و فقط با پرچم صریح، از پوشه
   محلی مشخص، هرگز در نصب عادی، بدون شبکه و دستگاه به‌صورت پیش‌فرض و با ثبت در
   Audit ممکن است؛ تفاوت دیگر فقط Log سطح Debug است.
4. `veytron tool test` تست سازگاری پروتکل و سناریوهای اعلامی توسعه‌دهنده را اجرا می‌کند.
5. `veytron tool package` Package امضاشده با Hash Pinning تولید می‌کند.

محیط Dev نباید رفتار متفاوتی از تولید داشته باشد؛ هر تفاوتی که در Dev دیده نمی‌شود
و در تولید می‌شکند، باگ SDK محسوب می‌شود.

## ۵. تست سازگاری

تست سازگاری رسمی بخشی از SDK است و پاس شدن آن شرط انتشار است:

- Handshake و مذاکره نسخه، از جمله رد نسخه ناسازگار.
- اعتبارسنجی ورودی و خروجی هر Capability با نمونه‌های معتبر و نامعتبر.
- Cancellation در مهلت مقرر پروتکل بومی.
- رفتار با Grant کمتر از درخواست و با Secret غایب.
- سقف منابع: Tool زیر محدودیت CPU و حافظه اعلامی خودش بماند.
- Event تکراری با `event_id` و ترتیب FIFO به ازای Publisher و دریافت `event_ack`.
- Fuzzing روی Decoder پروتکل و Manifest و استخراج آرشیو و تست خصمانه حافظه و CPU.
- برای Agent: Delegation به Agent دیگر با Sub-Budget، رد Delegation حلقه‌ای و
  عمق بیش از سقف Manifest، `budget_exceeded` وسط Run و لغو آبشاری؛ برای
  Provider مدل: برگرداندن مصرف واقعی و رفتار درست با Secret غایب.

## ۶. نسخه‌بندی و سازگاری

- نسخه Tool و نسخه هر Capability Semver است؛ تغییر ناسازگار Schema یا معناشناسی
  یعنی Major جدید. سازگاری یعنی Schema به‌علاوه رفتار، نه فقط Schema.
- Resolver Major دقیق می‌خواهد و بالاترین Minor/Patch سازگار را برمی‌گزیند؛
  Range دلخواه در Manifest و درخواست وجود ندارد.
- Runtime حداکثر دو Major پروتکل بومی را هم‌زمان پشتیبانی می‌کند و حذف Major قدیم
  حداقل یک نسخه Minor قبل اعلام می‌شود.
- SDK از نظر API عمومی همان قاعده را دارد: شکستن API یعنی Major جدید SDK.

## ۷. انتشار و اعتماد

- Package شامل Manifest امضاشده، باینری یا اسکریپت، Hash همه فایل‌ها و License است.
- نصب: بررسی امضا و Hash، نمایش Permission درخواستی و Side Effect هر Capability،
  تأیید کاربر، سپس ثبت در Registry. نصب بی‌صدا وجود ندارد.
- به‌روزرسانی Tool: نسخه جدید کنار نسخه قدیم نصب، مهاجرت داده Tool با نسخه
  قفل‌شده، Health Check و سپس جابه‌جایی اتمیک؛ شکست یعنی ماندن روی نسخه قدیم و
  ثبت در Audit. Grant به نسخه Tool و Hash Package گره خورده است؛ تغییر Grant در
  Update تأیید دوباره می‌خواهد و پوشه داده نسخه‌ها جدا یا مهاجرت آن صریح است.
- Trust Tier: `untrusted` پیش‌فرض، `verified` فقط با امضای کلید ناشر Pin‌شده و
  سابقه انتشار، `builtin` فقط برای Allowlist داخلی Core و `unsigned` فقط حالت
  Dev با شرایط بخش ۴. امضای هر کلید خودامضا معتبر نیست. Tier روی Policy
  پیش‌فرض اثر می‌گذارد، ولی هیچ Tierای Audit را حذف نمی‌کند.
- Tool جدید Built-in شدن نیازمند ADR است؛ مسیر عادی انتشار همیشه Out-of-Process است.

## ۸. مستندات توسعه‌دهنده

- مستندات عمومی SDK و نمونه‌ها از روز اول انگلیسی‌اند؛ این مجموعه فارسی مرجع داخلی است.
- هر Capability نمونه در مستندات باید تست اجرایی داشته باشد؛ نمونه بدون تست منتشر نمی‌شود.
- Changelog هر نسخه SDK و پروتکل عمومی است و تغییرات ناسازگار در ابتدای آن می‌آید.

## ۹. معیار پذیرش

- توسعه‌دهنده بیرونی بدون خواندن کد Runtime، با SDK یک Tool Event‌محور بسازد و
  تست سازگاری را پاس کند.
- Manifest ناقص یا Permission بدون سقف در مرحله `validate` رد شود، نه هنگام اجرا.
- Package دارای Symlink یا مسیر `../` یا Manifest دست‌کاری‌شده پس از امضا رد شود.
- Package دست‌کاری‌شده در نصب و در بارگذاری هر دو رد شود.
- Tool نمونه Python روی همان پروتکل، بدون تغییر Runtime، کار کند.
- Agent Manifest ناقص — بدون `model_binding` یا `system_prompt_ref` یا سقف
  Budget یا با عمق Delegation بیش از ۳ یا فیلد «اصلی بودن» — در `validate`
  رد شود، نه هنگام اجرا؛ Agent خارجی نمونه با SDK به یک Sub-Agent و یک
  Capability `llm.*` Delegation کند و از Sub-Budget خودش بیرون نزند.

## اسناد مرتبط

- [پروتکل بومی](native-protocol.md)
- [آداپتور MCP](mcp-adapter.md)
- [Process Host](process-host.md)
- [پیکربندی و Secret](../05-data/config-and-secrets.md)
