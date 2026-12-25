# آداپتور MCP

**هدف این سند:** تعریف نگاشت دقیق MCP به مدل Capability در Veytron، چرخه Session، احراز هویت، مسیریابی Sampling از راه Capabilityهای `llm.*` و نرمال‌سازی خطا.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. جایگاه و اصل حاکم

MCP پروتکل callable کردن Tool است، نه Runtime. آداپتور MCP در crate
`veytron-runtime` (ماژول `mcp`) با SDK رسمی Rust یعنی `rmcp` پیاده می‌شود و هر
MCP Server را به‌صورت یک Provider وارد Registry می‌کند. اجرا همچنان از مسیر واحد
Veytron می‌گذرد: Principal احرازشده (`user|agent|workflow-run|tool`) از Trigger
source (`manual|schedule|event`) جداست و Policy روی Principal اعمال می‌شود، نه روی
ادعای صدا زننده. Policy و Audit قبل از رسیدن درخواست به آداپتور اعمال می‌شوند. آداپتور هیچ مسیر
اجرای مستقلی ندارد و حق دور زدن Policy را ندارد.

قاعده مرزی: آداپتور فقط ترجمه می‌کند؛ تصمیم‌گیری (Resolver، Policy، Scheduler)
در Runtime است. اگر قابلیتی در MCP معادل Veytron ندارد، آداپتور آن را رد می‌کند،
نه اینکه رفتار جدید اختراع کند. مدل‌های AI هم Capabilityهای سیستم‌اند
(`llm.chat` و `llm.embed` و `llm.vision` و `llm.transcribe`)، نه منبعی بیرون از
Runtime؛ بنابراین هیچ مسیر MCPای — از جمله Sampling — دسترسی مستقیم به مدل،
Endpoint مدل یا کلید مدل نمی‌گیرد و همه از همان مسیر Policy و Budget و Audit
Capabilityهای `llm.*` می‌گذرد (بخش ۷). MCP Server با Sampling، Agent ثبت‌شده یا
Agent اصلی نمی‌شود و حق Delegation پیدا نمی‌کند.

## ۲. جدول نگاشت

| MCP | نگاشت در Veytron | نکات الزامی |
|---|---|---|
| Tool | یک Capability با `streaming: none` | Invocation-oriented؛ شناسه از نام Tool ساخته می‌شود |
| Resource (ثابت) | Capability یکتا `mcp.<server_id>.resource.<name-or-hash>` | فقط URI ثبت‌شده در Allowlist؛ `side_effect: read` |
| Resource Template | Capability یکتا به ازای هر Template با پارامترهای آن در Schema | URI ساخته‌شده باید دقیقاً با Template و Allowlist بخواند |
| Resource Subscription | Event با نوع `resource.changed` و فیلد `uri` | فقط اگر Server اعلان تغییر پشتیبانی کند |
| Prompt | قالب Prompt برای Agent؛ Capability نیست | داده نامعتبر است، نه دستور؛ سقف طول دارد |
| Sampling | فراخوانی داخلی Capability `llm.chat` از مسیر Runtime؛ پیش‌فرض `deny` | هرگز دسترسی مستقیم به مدل نیست؛ در MVP بدون Tool و با `includeContext: none`؛ بخش ۷ |
| Elicitation | درخواست ورودی از کاربر؛ **Approval نیست** | Form و URL جدا؛ بخش ۷ |
| Roots | فقط نسخه‌های Legacy؛ فهرست مسیرهای Path Grant | در نسخه‌های جدید Deprecated و استفاده نمی‌شود |
| Logging | فقط نسخه‌های Legacy؛ ورودی Log با `provider_id` | در نسخه‌های جدید Deprecated |
| Progress | به‌روزرسانی وضعیت Invocation | فقط اطلاع‌رسانی؛ تجمیع و سقف نرخ دارد |
| Ping | فقط نسخه‌های Legacy؛ Health Probe آداپتور | در نسخه‌های جدید وجود ندارد |

Resource با URI آزاد وجود ندارد: Schemeهای مجاز فقط همان‌هایی هستند که هنگام ثبت
Server تأیید شده‌اند، URI باید عیناً در Allowlist ثبت‌شده باشد یا از Template
تأییدشده ساخته شود، و `..` و مسیر مطلق خارج از Grant و آدرس داخلی شبکه (SSRF)
رد می‌شوند. سقف اندازه و MIME Type مجاز هر Resource در Descriptor ثبت می‌شود و
محتوای باینری فقط با سقف بخش ۹ پذیرفته می‌شود. Policy برای Resource بر اساس
شناسه یکتا و الگوی URI اعمال می‌شود، نه یک Capability عمومی مشترک.

## ۳. شناسه و نسخه Capability

- شناسه: `mcp.<server_id>.<tool_name>` که در آن `server_id` شناسه پایدار نصب است،
  نه نام نمایشی؛ تغییر نام نمایشی شناسه را عوض نمی‌کند.
- نسخه اعلامی Server نسخه پیاده‌سازی است، نه نسخه Schema؛ مبنای نسخه Capability
  نیست. برای هر Tool یک `descriptor_hash` از نام و Schema ورودی و خروجی و
  Annotation و Metadata ساخته و در ژورنال اجرا ثبت می‌شود؛ تغییر Hash نسخه داخلی
  Descriptor را بالا می‌برد، حتی اگر نسخه Server عوض نشده باشد.
- Resolver طبق قرارداد Capability عمل می‌کند: Major دقیق، بالاترین Minor/Patch سازگار،
  بدون Range دلخواه.
- تغییر Schema ورودی یا خروجی یک Tool بین دو اتصال، رویداد `capability.changed`
  تولید می‌کند و نسخه Registry را بالا می‌برد؛ اجرای در حال انجام با Schema قدیم تمام می‌شود.

## ۴. استنتاج Side Effect و Trust

Annotation در MCP فقط Hint است و **هرگز ورودی تصمیم امنیتی نیست**؛ Server نامطمئن
می‌تواند با `readOnlyHint: true` خود را خواندنی جا بزند. پیش‌فرض هر Provider
نامطمئن محافظه‌کارانه‌ترین حالت است:

| وضعیت | نتیجه |
|---|---|
| Provider نامطمئن، با یا بدون Annotation | `destructive + external + non_idempotent` |
| Annotationها (`readOnlyHint`، `destructiveHint`، `idempotentHint`، `openWorldHint`) | فقط پیشنهاد نمایشی در UI نصب؛ هیچ‌کدام طبقه را پایین نمی‌آورند |
| پایین آوردن طبقه | فقط با تأیید صریح کاربر به ازای همان Tool و `descriptor_hash`، امضای معتبر و سابقه اعتماد؛ در Audit ثبت می‌شود |
| سخت‌گیرانه‌تر کردن | همیشه و بدون تأیید اضافه ممکن است |

- Trust Tier پیش‌فرض `untrusted` است؛ ارتقا به `verified` فقط با امضای کلید
  ناشر Pin‌شده و Hash Pinning ممکن است.
- شرح و Schema هر Tool داده نامعتبر و بردار Prompt Injection است: سقف طول دارد،
  در Context با برچسب داده می‌آید و هنگام نصب به کاربر نشان داده می‌شود.

## ۵. نسخه پروتکل و چرخه عمر اتصال

نسخه‌های پشتیبانی‌شده صریح قفل‌اند و رفتار هر نسخه جدول خودش را دارد:

| نسخه MCP | مدل اتصال | Ping و Logging | Roots و Sampling |
|---|---|---|---|
| `2025-11-25` (اصلی) و `2025-06-18` (سازگاری) | Session حالت‌مند و Handshake | موجود | موجود، با Policy این سند |
| `2026-07-28` و جدیدتر | بدون Session پروتکلی؛ درخواست‌های چندمرحله‌ای | حذف‌شده | Deprecated؛ استفاده نمی‌شود |

- در MVP فقط Stdio محلی از مسیر Process Host پشتیبانی می‌شود؛ Streamable HTTP و
  OAuth به بعد از MVP موکول‌اند و تا آن زمان Server راه دور ثبت نمی‌شود.
- هر Provider Instance اتصال مستقل دارد؛ اشتراک اتصال بین دو Instance ممنوع است.
- مذاکره Protocol Version در آغاز اتصال است. نسخه پشتیبانی‌نشده یعنی Provider
  در وضعیت `unavailable` با دلیل `protocol_unsupported`؛ تلاش مجدد خودکار انجام نمی‌شود.
- بعد از اتصال، فهرست Tool و Resource و Prompt خوانده و Descriptorها در Registry
  ثبت می‌شوند. اعلان `list_changed` باعث بازخوانی و افزایش `registry_version` می‌شود.
  کشف MCP یعنی اجرای کد: Handshake ثبت در Sandbox محدود، بدون Secret و بدون شبکه
  انجام می‌شود و فرمان Server پیش از اولین اجرا به کاربر نشان و تأیید می‌شود.
- قطع اتصال: Invocation ارسال‌شده‌ای که پاسخش نرسیده `outcome_unknown` است، نه
  شکست قطعی؛ Provider وارد چرخه Restart با Backoff می‌شود (سند Process Host) و
  Subscriptionها بعد از اتصال مجدد دوباره برقرار می‌شوند.
- سقف هم‌زمانی پیش‌فرض هر اتصال: ۸ Invocation؛ مازاد در صف محدود ۳۲تایی می‌ماند
  و بعد از آن با خطای `overloaded` و `retry_after_ms` رد می‌شود.

## ۶. احراز هویت و Secret

- OAuth برای Server راه دور بعد از MVP است؛ وقتی بیاید، Access Token و Refresh
  Token فقط در OS Keychain ذخیره می‌شوند، هرگز در Config یا Manifest یا Log.
- برای Server محلی Stdio، Secret از کانال احرازشده Process Host (Pipe یا FD
  ناشناس) می‌رسد، نه Environment؛ نام Secretها در Manifest اعلام می‌شود، مقدارها نه.
  مسیر Legacy مبتنی بر Environment فقط با ریسک صریح سند Config و Secret مجاز است.
- انقضای Token: یک بار Refresh خودکار؛ شکست Refresh یعنی Provider `unavailable`
  با دلیل `auth_expired` و اعلان به کاربر، بدون حلقه تلاش مجدد.
- Token هرگز در پیام خطا، Audit Journal یا خروجی CLI چاپ نمی‌شود؛ Audit فقط
  `auth_method` و نتیجه را ثبت می‌کند.

## ۷. Sampling و Elicitation

### ۷٫۱ Sampling فقط از راه `llm.*`

- Sampling پیش‌فرض `deny` است و در نسخه‌های جدید MCP که Sampling حذف یا
  Deprecated شده، اصلاً عرضه نمی‌شود. فعال‌سازی آن یک Policy جدا می‌خواهد:
  `allow|ask|deny` به ازای هر Provider و هر Tool صدا زننده، با سقف Token و
  سقف هزینه روزانه. نبود Policy صریح یعنی رد، نه انتخاب مدل پیش‌فرض.
- درخواست Sampling پذیرفته‌شده به یک Invocation داخلی `llm.chat` ترجمه و مثل
  هر Capability دیگری اجرا می‌شود: Resolver یک Provider مدل از میان
  Providerهای ثبت‌شده `llm.*` (API سازگار با OpenAI، Ollama محلی یا
  Provider بومی) بر اساس Traitهای اعلامی — Context، Modality، هزینه، تأخیر و
  Locality/Privacy Class — به‌صورت قطعی (Deterministic) انتخاب می‌کند و
  انتخاب و دلیل آن در ژورنال ثبت می‌شود. آداپتور خودش به هیچ Endpoint مدلی
  وصل نمی‌شود، کلید مدل را نمی‌بیند و Secret مدل هرگز وارد Context یا پیام
  MCP نمی‌شود؛ کلید فقط نزد Provider مدل و در OS Keychain است.
- `modelPreferences` و Hintهای مدل در درخواست MCP داده نامعتبر و فقط Hint
  است، نه دستور انتخاب: نمی‌تواند Provider یا مدل مشخصی را تحمیل کند،
  Pinning محلی (Local-only) یا سقف هزینه Policy را دور بزند یا مدل گران‌تر
  از سقف مجاز بگیرد. اگر هیچ Provider مدلی با قیدهای Policy و Budget سازگار
  نباشد، پاسخ خطای `model_unavailable` است، نه سقوط بی‌صدا به مدل دیگر.
- Budget از بودجه همان زنجیره Principal کم می‌شود: اگر Invocation اصلی از
  Agent اصلی یا Sub-Agent آمده باشد، هزینه و Token Sampling از Sub-Budget
  همان Delegation کسر می‌شود و Principal Chain کامل
  (`user -> main agent -> sub-agent -> tool`) با Correlation ID در ژورنال
  ثبت می‌شود. رسیدن به سقف Token یا هزینه یا گام، خطای `budget_exceeded`
  می‌دهد و فراخوانی مدل انجام نمی‌شود؛ سقف روزانه Provider هم جدا اعمال
  می‌شود و هر دو سقف باید اجازه بدهند.
- در MVP Sampling دارای `tools` یا `toolChoice` ممنوع است و `includeContext`
  غیر از `none` رد می‌شود تا Server از مسیر مدل Capability دیگری را صدا نزند و
  داده Serverهای دیگر نشت نکند. Sampling حق فراخوانی `agent.run` یا هیچ
  Capability دیگری، Delegation یا تغییر Policy نمی‌دهد؛ خروجی مدل داده
  نامعتبر است و به‌عنوان نتیجه Sampling به Server برمی‌گردد، نه دستور Runtime.
- مدل و Provider مدل و Token ورودی و خروجی و هزینه و Correlation با
  Invocation اصلی در ژورنال ثبت می‌شود تا حسابرسی هزینه به ازای Principal
  Chain ممکن باشد. متن Prompt و پاسخ مدل در Audit ذخیره نمی‌شود، مگر با
  سیاست نگهداری صریح کاربر.
- Elicitation **Approval نیست** و جای تأیید Policy را نمی‌گیرد. دو حالت جدا دارد:
  Form mode با نمایش نام Provider و متن Server و هشدار اینکه ورودی مستقیم به
  Server می‌رسد؛ درخواست رمز و Token و کد یک‌بارمصرف در Form ممنوع است.
  URL mode فقط با نمایش دامنه کامل و رضایت صریح کاربر باز می‌شود.
  مهلت پاسخ ۱۲۰ ثانیه است و Timeout یعنی رد درخواست؛ این مهلت جزو Deadline
  اجرای ۶۰ ثانیه‌ای حساب نمی‌شود.

## ۸. نرمال‌سازی خطا، Timeout و Cancellation

| وضعیت MCP | خطای Veytron | قابل تلاش مجدد |
|---|---|---|
| خطای JSON-RPC از Tool | `tool_error`؛ متن اصلی ماسک‌شده و بریده‌شده در `detail` | خیر |
| `isError: true` در نتیجه | `tool_error` | خیر |
| Timeout پس از ارسال | `outcome_unknown` | فقط Idempotent یا Keyed با همان کلید |
| قطع Transport پس از ارسال | `outcome_unknown` | فقط Idempotent یا Keyed با همان کلید |
| قطع Transport پیش از ارسال | `provider_unavailable` | بله، با Backoff و `retry_after_ms` |
| رد Policy | `policy_denied` (قبل از ارسال) | خیر |
| Sampling بدون Policy یا فراتر از سقف Token/هزینه | `policy_denied` یا `budget_exceeded` (مدل صدا زده نمی‌شود) | خیر |
| نبود Provider مدل سازگار با Policy برای Sampling | `model_unavailable` | فقط با تغییر Policy یا در دسترس شدن Provider |
| ورودی نامعتبر نسبت به Schema | `invalid_input` (قبل از ارسال) | خیر |
| لغو توسط صدا زننده | `cancelled` | خیر |

- Deadline پیش‌فرض هر Invocation برابر ۶۰ ثانیه در کل سیستم است و انتظار Approval
  جزو آن حساب نمی‌شود؛ سقف مطلق ۱۰ دقیقه است، مگر Descriptor مقدار دیگری اعلام کند.
- Cancellation اعلان MCP است و پاسخ قطعی ندارد: Invocation به وضعیت
  `cancel_requested` می‌رود و نتیجه دیررس دور انداخته می‌شود. بستن اتصال و Restart
  Provider فقط پس از چند لغو ناموفق پیاپی، نقض پروتکل یا Deadline سخت انجام
  می‌شود تا Invocationهای سالم دیگر قربانی نشوند؛ وضعیت آن‌ها هنگام بستن اتصال
  `outcome_unknown` در ژورنال ثبت می‌شود.
- اعتبارسنجی خروجی سه حالت دارد: `structuredContent` با Output Schema سنجیده
  می‌شود؛ محتوای بدون Schema با سقف اندازه و نوع مجاز پذیرفته و «بدون قرارداد»
  علامت می‌خورد؛ خروجی نامعتبر خطای `invalid_output` است و در نرخ خطای منتسب به
  Provider شمرده می‌شود. متن خام خطا پیش از ذخیره یا نمایش ماسک و بریده می‌شود.

## ۹. محدودیت‌ها

| مورد | سقف |
|---|---|
| پیام JSON-RPC | ۱۶ MiB؛ بزرگ‌تر یعنی رد و بستن اتصال |
| هر رویداد SSE و کل پاسخ جریانی | هر کدام سقف جدا: رویداد ۱۶ MiB، کل پاسخ ۶۴ MiB |
| داده باینری Base64 | حداکثر ۱۲ MiB داده خام در هر پیام |
| تعداد Tool هر Server | ۲۵۶ |
| طول نام Tool | ۱۲۸ نویسه |
| عمق Schema تو در تو | ۱۶ |
| صف Invocation هر اتصال | ۳۲ |
| مهلت راه‌اندازی فرایند / Handshake / اولین فهرست | جدا و قابل تنظیم: ۳۰ / ۱۰ / ۱۰ ثانیه |
| مهلت Elicitation | ۱۲۰ ثانیه، خارج از Deadline اجرا |

Blob Handle مفهوم داخلی پروتکل بومی است و برای MCP Server خارجی معنا ندارد؛ داده
باینری MCP یا Base64 با سقف بالا می‌آید یا با Resource URI موقت و امضاشده.

## ۱۰. معیار پذیرش

- یک MCP Server واقعی Stdio از هر نسخه پشتیبانی‌شده بدون تغییر کد به Registry وصل شود.
- اجرای Tool برای هر Principal و Trigger از یک مسیر و با Policy و Audit یکسان انجام شود.
- Tool با `readOnlyHint: true` از Provider نامطمئن همچنان `destructive` طبقه‌بندی شود؛ تست جعل Annotation.
- URI خارج از Allowlist و آدرس داخلی شبکه در Resource رد شود؛ تست SSRF و Path Traversal.
- Sampling بدون Policy صریح و Sampling دارای Tool هرگز به مدل نرسد؛ تست خودکار.
- Sampling مجاز فقط به‌صورت Invocation داخلی `llm.chat` اجرا شود: تست ثابت کند
  آداپتور به Endpoint مدل وصل نمی‌شود، کلید مدل در پیام MCP و Log و ژورنال نیست،
  Hint مدل نمی‌تواند Pinning محلی یا سقف هزینه را دور بزند و هزینه از
  Sub-Budget همان Principal Chain کسر و با `budget_exceeded` متوقف می‌شود.
- لغو یک Invocation، Invocationهای سالم هم‌زمان را نکشد و وضعیت آن‌ها `outcome_unknown` ثبت شود.
- هیچ Tokenی در فایل Config، Log یا Audit یافت نشود؛ تست جست‌وجوی رشته‌ای روی خروجی‌ها.

## اسناد مرتبط

- [پروتکل بومی](native-protocol.md)
- [SDK توسعه‌دهنده Tool](sdk.md)
- [Process Host](process-host.md)
- [پیکربندی و Secret](../05-data/config-and-secrets.md)
- [Storage](../05-data/storage.md)
