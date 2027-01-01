# مدل تهدید Veytron

**هدف این سند:** تعریف دارایی‌ها، مهاجمان، مرزهای اعتماد و تهدیدهای مشخص Veytron و کنترل متناظر هر تهدید.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. اصل بنیادی

Veytron یک Runtime محلی است که کد دلخواه (Tool) روی ماشین کاربر اجرا می‌کند، به
فایل‌ها، شبکه، دوربین، میکروفون و Secretهای کاربر دسترسی بالقوه دارد و ممکن است
Agent بر اساس خروجی Toolها تصمیم بگیرد. بنابراین مدل تهدید آن از روز اول جزئی از
معماری است، نه لایه‌ای که بعداً اضافه شود.

قاعده کلی: **هر داده‌ای که از Tool، Event، حافظه، شبکه یا مدل می‌آید «داده» است،
نه «دستور».** هیچ محتوایی خارج از کانال کاربر نمی‌تواند Policy را تغییر دهد،
Approval را دور بزند یا سطح دسترسی Agent را بالا ببرد.

در Veytron هیچ Agent هسته‌ای (Built-in Core Agent) وجود ندارد. کاربر چند Agent
ثبت می‌کند و حداکثر یکی را به‌عنوان **Agent اصلی (Main Agent)** تعیین می‌کند؛
Agent اصلی درخواست‌های کاربر را به‌صورت پیش‌فرض دریافت و Agentهای دیگر
(Providerهای `agent.run`)، Toolها و قابلیت‌های مدل (`llm.*`) را هماهنگ می‌کند.
این جایگاه یک Grant دامنه‌دار است، نه دور زدن Policy: Agent اصلی هم صدا زننده‌ای
نامطمئن است و هر عمل آن از همان Policy و Approval می‌گذرد. بدون هیچ Agent اصلی،
Runtime قطعی (Workflow و Schedule و اجرای مستقیم) کامل کار می‌کند.

## ۲. دارایی‌ها

| دارایی | نمونه | حساسیت |
|---|---|---|
| Secretها | API key، OAuth token، رمز سرویس‌ها | بحرانی |
| فایل‌های کاربر | اسناد، عکس، کد، کلید SSH | بحرانی |
| داده شخصی | Activity، تقویم، مکان، صدا، تصویر | بالا |
| یکپارچگی سیستم | اجرای کد، تغییر فایل، نصب نرم‌افزار | بالا |
| Audit Journal | تاریخچه اجراها و Approvalها | بالا |
| حافظه و Knowledge | واقعیت‌های ثبت‌شده درباره کاربر | متوسط تا بالا |
| دسترس‌پذیری | CPU، باتری، دیسک، پهنای باند | متوسط |
| هویت دستگاه | کلید هویت Ed25519 و کلید استاتیک X25519 دستگاه | بحرانی |
| تعیین Agent اصلی | `main_agent_id`، Agent Registry و Manifest هر Agent | بالا |
| کلید و بودجه مدل | کلید Provider مدل، سقف Token و هزینه هر Agent | بحرانی / بالا |
| Context ارسالی به مدل | Prompt و داده‌ای که به Provider ابری می‌رود | بالا |

## ۳. مهاجمان و منابع تهدید

| مهاجم / منبع | توانایی فرض‌شده | هدف محتمل |
|---|---|---|
| Tool شخص ثالث مخرب یا آلوده | اجرای کد با کاربر سیستم‌عامل، اگر مهار نشود | سرقت داده، پایداری، باج‌افزار |
| MCP Server خارجی | برگرداندن خروجی دست‌کاری‌شده، Sampling و Elicitation | Prompt Injection، فریب کاربر |
| محتوای آلوده (وب، ایمیل، سند، Event) | متن حاوی دستور جعلی برای Agent | اجرای عمل بدون رضایت کاربر |
| مدل زبانی خطاکار یا دست‌کاری‌شده | پیشنهاد Tool Call اشتباه یا مخرب | عمل مخرب با ظاهر مشروع |
| مهاجم شبکه محلی | اسکن پورت، جعل سرویس محلی | دسترسی به Daemon یا IPC |
| مهاجم Remote / Relay | مشاهده ترافیک، تلاش برای جعل دستگاه | شنود، اجرای از راه دور |
| کاربر محلی دیگر روی همان ماشین | دسترسی به Socket یا Named Pipe | اجرای Capability با هویت قربانی |
| خود کاربر با خطای انسانی | Approval شتاب‌زده، نصب Package ناشناس | دور زدن ناخواسته کنترل‌ها |
| بدافزار یا Agent هم‌کاربر با دسترسی Shell | اجرای CLI و اتصال به IPC با همان کاربر سیستم‌عامل | جعل Approval، تغییر Policy، خواندن Secret |
| تعریف Workflow یا Schedule واردشده مخرب | ماندگاری اجرای آینده از یک تأیید لحظه‌ای | اجرای تکرارشونده بدون رضایت آگاهانه |
| Tool با Grant خواندن Clipboard یا دامنه مجاز | نشت داده از کانال مجاز، DNS Tunnelling داخل دامنه مجاز | Exfiltration بدون نقض ظاهری Grant |
| Agent اصلی آلوده یا دست‌کاری‌شده | دیدن Catalog، Delegation به Sub-Agent، پیشنهاد عمل حساس | گسترش شعاع آسیب (Blast Radius) در کل سیستم |
| Sub-Agent یا Process Agent خارجی مخرب | خروجی حاوی دستور جعلی، حلقه Delegation، مصرف بودجه | Prompt Injection به Agent اصلی، اتمام هزینه |
| Provider مدل ابری یا Endpoint جعلی | دیدن Context ارسالی، برگرداندن خروجی دست‌کاری‌شده | Exfiltration داده، تصمیم مخرب Agent |

مهاجم با دسترسی فیزیکی کامل و رمز کاربر خارج از دامنه این مدل است؛ در آن حالت
تنها کنترل مؤثر رمزنگاری دیسک سیستم‌عامل است.

## ۴. مرزهای اعتماد

```text
[User] --approval/CLI--> [Daemon: Policy + Audit + Executor]
                              |
        +---------------------+----------------------+
        |                     |                      |
 [Built-in allowlist]  [Native Tool process]  [MCP Server process]
   داخل Daemon           sandbox + grant        sandbox + grant
                              |
                        [OS resources: FS / Net / Devices]
[Remote device] --E2E relay--> [Daemon]   (Remote نمی‌تواند Policy محلی را دور بزند)
[LLM / Agent] --پیشنهاد Tool Call--> [Policy]   (Agent صدا زننده است، نه مرجع اعتماد)
[User] --تعیین Agent اصلی--> [Daemon]  (فقط تعاملی + احراز مجدد سیستم‌عامل، با Audit)
[Agent اصلی] --Delegation + Sub-Budget--> [Sub-Agent] --Tool Call--> [Policy]
[Agent] --llm.*--> [Daemon: Routing + Keychain] --> [Provider مدل ابری / محلی]
```

- تنها مرجع تصمیم امنیتی، لایه Policy داخل Daemon است.
- **Principal احرازشده** (User، Agent، Workflow-run، Tool) از **Trigger source**
  (Schedule، Event، دستی) جداست؛ Policy روی Principal اعمال می‌شود، نه روی ادعای صدا زننده.
  Schedule و Event کنشگر نیستند و هویت مستقلی ندارند.
- هر نشست IPC یک توکن ۲۵۶‌بیتی per-session دارد که در فایل فقط‌کاربر یا Keychain نگه داشته
  می‌شود و PID همتا با فرایند مورد انتظار تطبیق داده می‌شود؛ ادعای نقش User بدون توکن رد می‌شود.
- Approval فقط از TTY تعاملی یا UI خود Veytron ممکن است و به
  `hash(capability, provider, input, grant_version, policy_version)` گره خورده است؛
  تغییر Policy و ثبت Workflow احراز مجدد سیستم‌عامل می‌خواهد و فرمان تغییردهنده CLI
  بدون TTY رد می‌شود. Agent، Workflow و Event از یک مسیر اجرا عبور می‌کنند.
- Built-inها داخل مرز اعتماد Daemon هستند؛ به همین دلیل فقط Allowlist محدود و بدون IO مجاز است.
- هر Process بیرونی، حتی Tool رسمی، بیرون مرز اعتماد فرض می‌شود و Grant صریح می‌خواهد؛
  Process Agent خارجی هم دقیقاً مثل Tool در Sandbox و با Grant صریح اجرا می‌شود.
- تعیین، جایگزینی یا حذف Agent اصلی (`main_agent_id`) فقط با کنش مستقیم کاربر در
  کانال تعاملی (TTY یا UI خود Veytron) به‌همراه احراز مجدد سیستم‌عامل ممکن است و
  در Audit ثبت می‌شود. هیچ Agentی نمی‌تواند خودش یا دیگری را Agent اصلی کند.
- امتیاز Agent اصلی Grant دامنه‌دار است، نه معافیت از Policy: دریافت پیش‌فرض
  درخواست کاربر، دیدن Catalog شامل Agentها و Toolها و قابلیت‌های مدل، و Delegation
  با Sub-Budget. Agent اصلی نمی‌تواند Policy را تغییر دهد، Agent اصلی تعیین کند،
  Workflow ثبت کند (فقط پیش‌نویس پیشنهاد می‌دهد تا کاربر تأیید کند) یا عمل خودش
  و Sub-Agentهایش را تأیید کند.
- زنجیره Principal هر اجرا در ژورنال ثبت می‌شود: `user -> main -> sub -> tool`،
  با `correlation_id` مشترک؛ Policy روی کل زنجیره اعمال می‌شود، نه فقط صدا زننده آخر.

## ۵. تهدیدها و کنترل‌ها

| # | تهدید | کنترل الزامی | سند جزئیات |
|---|---|---|---|
| T1 | Tool مخرب فایل‌های کاربر را می‌خواند یا حذف می‌کند | Grant مسیر به ازای هر Tool، پیش‌فرض deny، Approval برای destructive | sandbox-and-permissions |
| T2 | Tool داده را به شبکه می‌فرستد (exfiltration) | Egress Proxy نزد Daemon با Allowlist دامنه/پورت، پیش‌فرض بدون شبکه؛ قاعده جریان داده خواندن حساس به خروجی | sandbox-and-permissions |
| T3 | Prompt Injection از خروجی Tool/Event/حافظه | محتوا داده است نه دستور؛ عمل حساس همیشه از Policy و Approval می‌گذرد | همین سند §۶ |
| T4 | Agent سطح دسترسی خودش را بالا می‌برد | Agent حق تغییر Policy و ثبت Workflow ندارد؛ تغییر Policy فقط TTY/UI با احراز مجدد سیستم‌عامل | sandbox-and-permissions |
| T5 | سرقت Secret از Config یا Log یا Manifest | Secret فقط در OS Keychain، تحویل از IPC احرازشده یا FD، ممنوعیت در Log و Manifest | sandbox-and-permissions |
| T6 | Package آلوده یا جعلی نصب می‌شود | امضای minisign، Hash Pinning، استخراج امن آرشیو، پوشه نصب فقط‌خواندنی و Hash کل Closure | supply-chain |
| T7 | به‌روزرسانی آلوده یا قدیمی Daemon را جایگزین می‌کند | متادیتای TUF-lite با شماره ترتیبی و انقضا و کف نسخه، امضای Release، Rollback کنترل‌شده | supply-chain و packaging |
| T8 | کاربر محلی دیگر یا Process هم‌کاربر به IPC وصل می‌شود | ACL و مجوز Socket، توکن نشست ۲۵۶‌بیتی، تطبیق PID همتا | sandbox-and-permissions |
| T9 | Tool منابع را تمام می‌کند (CPU/RAM/باتری) | سقف منابع Job Object / cgroups، Timeout، Circuit Breaker | sandbox-and-permissions |
| T10 | Restart Storm یا Crash Loop | Backoff نمایی، سقف Restart، Circuit Breaker | sandbox-and-permissions |
| T11 | حافظه با واقعیت جعلی آلوده می‌شود | Provenance هر واقعیت، قرنطینه ادعای مدل تا تأیید | همین سند §۸ |
| T12 | Relay یا سرور Remote متن پیام را می‌خواند | رمزنگاری سرتاسری Noise IK با X25519 جدا و گواهی Ed25519 | remote-and-devices |
| T13 | دستگاه دزدیده‌شده از راه دور فرمان می‌دهد | ابطال دستگاه، Policy محلی غیرقابل دور زدن | remote-and-devices |
| T14 | Audit دست‌کاری، بازنویسی یا از انتها کوتاه می‌شود | زنجیره Hash با Checkpoint امضاشده و Anchor در Keychain؛ Tamper-Evident، نه «غیرقابل ویرایش» | همین سند §۹ |
| T15 | Sampling در MCP از مدل کاربر سوءاستفاده می‌کند یا Tool دوم اجرا می‌کند | پیش‌فرض deny؛ Sampling دارای Tool در MVP ممنوع؛ سقف هزینه و Token | sandbox-and-permissions |
| T16 | Elicitation جعلی کاربر را فریب می‌دهد | Elicitation معادل Approval نیست؛ نمایش جدا با منشأ Server و قواعد URL Mode | ui-and-cli |
| T17 | Agent اصلی آلوده شعاع آسیب بزرگی دارد | Grant دامنه‌دار، نه دور زدن Policy؛ ممنوعیت تغییر Policy، تعیین Agent اصلی، ثبت Workflow و تأیید عمل خود؛ Approval برای عمل حساس | همین سند §۷ |
| T18 | حلقه یا انفجار Delegation میان Agentها | سقف عمق ۳، تشخیص چرخه (Cycle Detection) روی زنجیره Principal، سقف Delegation موازی | sandbox-and-permissions |
| T19 | اتمام هزینه و Token با Delegation تودرتو | Sub-Budget بریده‌شده از بودجه والد، حسابداری هزینه به ازای زنجیره Principal، خطای `budget_exceeded` | sandbox-and-permissions |
| T20 | Prompt Injection از خروجی Sub-Agent یا مدل به Agent اصلی | خروجی هر Agent و مدل داده است نه دستور؛ عمل حساس همچنان Approval می‌خواهد | همین سند §۶ و §۷ |
| T21 | Provider مدل Context را نگه می‌دارد یا نشت می‌دهد | کلاس حریم خصوصی (Privacy Class) هر Provider، Pinning فقط‌محلی (Local-Only)، نمایش مقصد پیش از ارسال حساس | همین سند §۷ |
| T22 | Process Agent خارجی مانند Tool مخرب عمل می‌کند | Sandbox و Grant دقیقاً مثل Tool؛ Manifest با مجموعه Capability مجاز | sandbox-and-permissions |
| T23 | جعل تعیین Agent اصلی از مسیر غیرتعاملی یا Remote | فقط کانال تعاملی کاربر + احراز مجدد سیستم‌عامل، ثبت Audit؛ Remote نمی‌تواند تعیین را عوض کند | remote-and-devices |

## ۶. Prompt Injection و نقش Agent

- خروجی Tool، محتوای Resource، Event و واقعیت حافظه هرگز به‌عنوان دستور سیستم تفسیر نمی‌شوند.
- Agent فقط پیشنهاد Tool Call می‌دهد؛ Executor پس از بررسی Policy اجرا می‌کند.
- عمل‌های `write`، `external` و `destructive` برای صدا زننده Agent پیش‌فرض `ask` هستند.
- Approval باید خلاصه عمل، Capability، Provider، ورودی مؤثر و Side Effect را نشان دهد و به
  Hash همان درخواست گره بخورد؛ Retry روی Provider دیگر یا ورودی دیگر تأیید تازه می‌خواهد.
  تأیید کلی و بی‌قید («همیشه اجازه بده») فقط برای Capability مشخص و محدوده Grant مشخص ممکن است.
- خروجی Sub-Agent و خروجی مدل (`llm.*`) برای Agent اصلی دقیقاً مثل خروجی Tool
  داده نامطمئن است، نه دستور و نه تأیید: دستور جعلی داخل نتیجه Delegation یا پاسخ
  مدل نمی‌تواند Approval بسازد، بودجه را بالا ببرد یا Delegation تازه‌ای را بدون
  بررسی Policy و سقف‌های §۷ آغاز کند. نتیجه Agent با منشأ و زنجیره Principal برچسب می‌خورد.
- شرح و Schema Capability از Manifest یا MCP Server شخص ثالث هم داده نامطمئن و بردار
  Prompt Injection است؛ سقف طول دارد و هنگام نصب به کاربر نشان داده می‌شود.
- Agent نمی‌تواند Policy، Grant یا Audit را بخواند یا تغییر دهد، مگر خواندن محدود
  فهرست Capabilityهای مجاز خودش از Catalog.
- اگر مدل خطا کند یا دست‌کاری شده باشد، بدترین پیامد باید «درخواست Approval اضافی»
  یا «اجرای ردشده» باشد، نه اجرای بی‌صدا.

## ۷. Agent اصلی، Delegation و مدل‌ها

### شعاع آسیب Agent اصلی آلوده

Agent اصلی به‌خاطر دیدن Catalog کامل و حق Delegation، جذاب‌ترین هدف است؛ پس
بدترین حالت آلودگی آن باید از پیش محدود شده باشد:

- Agent اصلی آلوده حداکثر می‌تواند در محدوده Grant و مجموعه Capability مجاز
  خودش عمل حساس «پیشنهاد» کند؛ هر `write` و بالاتر Approval کاربر می‌خواهد و
  Agent اصلی نمی‌تواند عمل خودش یا Sub-Agentهایش را تأیید کند.
- تغییر Policy، تعیین یا جایگزینی Agent اصلی، ثبت Workflow و بالا بردن بودجه یا
  Grant خودش برای Agent اصلی ممنوع است؛ تلاش آن رد و در Audit ثبت می‌شود.
  پیشنهاد پیش‌نویس Workflow ممکن است، اما ثبت فقط با تأیید کاربر انجام می‌شود.
- Delegation قدرت تازه نمی‌سازد: Policy Sub-Agent اشتراک (Intersection) Policy
  والد و Manifest خودش است و هرگز از والد شل‌تر نمی‌شود؛ Sub-Agent نمی‌تواند
  Capabilityای را اجرا کند که والد حقش را ندارد.
- حذف یا جایگزینی Agent اصلی توسط کاربر فوری اثر می‌کند: Delegationهای در حال
  اجرا لغو یا تا پایان بودجه جاری محدود می‌شوند و درخواست‌های تازه کاربر صف
  می‌شوند یا با خطای ساخت‌یافته رد می‌شوند؛ Workflow و Schedule قطعی بی‌اثر می‌مانند.

### حلقه Delegation و اتمام هزینه

- سقف عمق Delegation برابر ۳ است؛ تشخیص چرخه روی زنجیره Principal انجام می‌شود
  و بازگشت به Agent حاضر در زنجیره با خطای `delegation_cycle` رد می‌شود.
- سقف Delegation موازی per Agent و per درخواست کاربر وجود دارد تا انفجار
  Fan-Out منابع و هزینه را تمام نکند.
- هر Delegation یک Sub-Budget (Token، هزینه، گام، زمان) دارد که از بودجه والد
  بریده می‌شود؛ مجموع مصرف فرزندان نمی‌تواند از بودجه والد بیشتر شود و حسابداری
  هزینه و Token به ازای زنجیره Principal انجام می‌شود، نه فقط Agent آخر.
  رسیدن به سقف یعنی خطای ساخت‌یافته `budget_exceeded` و توقف همان شاخه، نه ادامه بی‌صدا.

### مدل‌ها و Providerها

- مدل‌ها قابلیت‌های سیستم‌اند (`llm.chat`، `llm.embed`، `llm.vision`،
  `llm.transcribe`) با چند Provider؛ Routing بر اساس ویژگی اعلام‌شده (Context،
  Modality، هزینه، تأخیر، Locality و Privacy Class) قطعی و ثبت‌شده است.
- هر Provider کلاس حریم خصوصی دارد (محلی، ابری با نگهداری، ابری بدون نگهداری
  اعلام‌شده)؛ Pinning فقط‌محلی برای Agent یا داده حساس یعنی هیچ Contextای به
  Provider ابری نمی‌رود و نبود Provider محلی خطای `model_unavailable` است، نه
  سقوط بی‌صدا به ابر. ادعای Provider درباره نگهداری داده، ادعای اوست و Veytron
  آن را راستی‌آزمایی‌شده جلوه نمی‌دهد.
- کلید Provider فقط در Keychain است و هرگز وارد Context، Prompt یا خروجی Tool
  نمی‌شود؛ فراخوانی `llm.*` را Daemon انجام می‌دهد و Agent فقط نتیجه را می‌بیند.
- Process Agent خارجی مثل Tool در Sandbox اجرا می‌شود؛ Agent Loop داخلی هم
  دسترسی مستقیم IO ندارد و همه عمل‌هایش از Policy و `llm.*` می‌گذرد.

## ۸. یکپارچگی حافظه

- هر واقعیت Provenance دارد: منبع، زمان، Confidence و `asserted_by` از میان user/tool/model.
- واقعیت ادعاشده توسط مدل تا تأیید کاربر یا تأیید مستقل منبع دوم در قرنطینه می‌ماند
  و مبنای عمل حساس نمی‌شود.
- کاربر می‌تواند هر واقعیت را ببیند، اصلاح کند و حذف کند؛ حذف در Audit ثبت می‌شود.

## ۹. Audit Journal

- هر اجرا، Approval، رد Policy، تغییر Grant و نصب/حذف Tool در ژورنال Append-only ثبت می‌شود؛
  تعیین و حذف Agent اصلی، هر Delegation با Sub-Budget آن و مصرف Token و هزینه هر
  فراخوانی `llm.*` با Provider مقصد هم ثبت می‌شود.
- هر رکورد زنجیره کامل Principal (`user -> main -> sub -> tool`) را دارد تا معلوم
  باشد هر عمل به درخواست چه کسی و از مسیر کدام Agentها انجام شده است.
- هر رکورد شامل `correlation_id`، صدا زننده، Capability، Provider، تصمیم Policy،
  زمان شروع/پایان و نتیجه است؛ Secret و محتوای حساس در ژورنال ذخیره نمی‌شود.
- رکوردها با Hash رکورد قبلی زنجیره می‌شوند؛ Checkpoint با کلید دستگاه (Ed25519) امضا و
  Head زنجیره بیرون از دیتابیس Anchor می‌شود تا بازنویسی کل زنجیره و حذف انتهای آن هم کشف شود.
  این Tamper-Evident است، نه «غیرقابل ویرایش»؛ Append-only رفتار برنامه است، نه ویژگی ذخیره‌سازی.
  پیاده‌سازی (ایشوی #74): کلید در فایل فقط‌کاربر (`audit-checkpoint.key` با حالت 0600) کنار
  دیتابیس است، نه Keychain، چون Daemon باید بدون حضور کاربر امضا کند و Keychain قفل یا غایب
  نباید امضا را متوقف یا به Fallback خاموش تبدیل کند؛ پوشه داده بیرون از همه Path Grantهاست.
  Checkpoint روی هر Append، پس از تغییرهای Policy/Grant، هنگام شروع/پایان Daemon، دوره‌ای
  در حلقه Daemon و دستی با `audit checkpoint` (تعاملی + تأیید + احراز مجدد) نوشته می‌شود.
  `audit verify` Fail-Closed است: دست‌کاری میانی، کوتاه‌کردن انتها، حذف Anchor و عقب‌بودن
  Checkpoint از Head همگی رد می‌شوند. اولین Checkpoint روی زنجیره قدیمی Trust-on-First-Use است.
- تراکنش Audit و Offset و Intent ژورنال با `synchronous = FULL` نوشته می‌شود تا قطع برق
  رکورد تصمیم امنیتی را از دست ندهد.
- نگهداری ژورنال اجرا پیش‌فرض ۹۰ روز است؛ Audit حذف خودکار ندارد و چرخش و بایگانی آن با
  Tombstone حاوی آخرین Hash و شمار رکورد انجام می‌شود. پر شدن دیسک برای Audit یعنی
  Fail-Closed: اجرای حساس متوقف می‌شود، نه ادامه بدون Audit.

## ۱۰. فرض‌ها و خارج از دامنه

- سیستم‌عامل و حساب کاربر سالم فرض می‌شوند؛ بدافزار هم‌سطح کاربر با دسترسی کامل به
  فایل‌های کاربر خارج از دامنه است و این ریسک باقی‌مانده صریح اعلام می‌شود. با این حال
  Approval و تغییر Policy نباید از مسیر غیرتعاملی همان کاربر قابل جعل باشند و Sandbox
  سطح حمله Tool را از «کل ماشین» به «Grantهای صریح» محدود می‌کند.
- **ریسک باقی‌مانده IPC هم‌کاربر (صریح):** توکن نشست ۲۵۶‌بیتی در فایل فقط‌کاربر
  (`0600` / DACL فقط مالک) نگه داشته می‌شود و PID همتا از هسته گرفته و با PID
  اعلام‌شده تطبیق داده می‌شود؛ این کنترل کاربر محلی دیگر و جعل PID/Confused Deputy
  را می‌بندد، اما Process مخرب هم‌کاربر می‌تواند فایل توکن را بخواند و دقیقاً مثل CLI
  خود کاربر به IPC وصل شود و نقش User بگیرد. هیچ سازوکار IPC هم‌سطح کاربر نمی‌تواند
  بدافزار هم‌کاربر را از CLI مشروع کاربر تشخیص دهد؛ این ریسک پذیرفته و صریح است.
  آنچه همچنان جلوی آن می‌ایستد: Policy و Approval گره‌خورده به Hash درخواست برای
  عمل‌های `ask` (بدون TTY تعاملی، `ask` در Daemon رد می‌شود)، احراز مجدد سیستم‌عامل
  برای تغییر Policy و تعیین Agent اصلی، و Audit هر نشست و هر رد احراز هویت IPC.
- لغو Grant برای Tool Long-Lived در حال اجرا یعنی توقف یا Restart اجباری آن؛ Grant لغوشده
  روی Instance زنده ادامه پیدا نمی‌کند. پر کردن ژورنال و Audit با سیل Event هم تهدید
  دسترس‌پذیری است و سقف نرخ و حجم دارد.
- امنیت فیزیکی و رمزنگاری دیسک مسئولیت سیستم‌عامل است.
- RBAC سازمانی وجود ندارد؛ مدل تک‌کاربره است، اما هر رکورد از روز اول `owner_id`
  و `device_id` دارد و Policy روی مفهوم Subject انتزاعی ساخته می‌شود.

## ۱۱. معیار پذیرش

1. Tool بدون Grant شبکه نتواند هیچ اتصال خروجی بسازد؛ تست خودکار per-OS: Windows با
   AppContainer اجباری، Linux با Landlock؛ روی macOS برای باینری دلخواه ادعای Sandbox
   فایل‌سیستم وجود ندارد و پذیرش آن جدا و صریح است.
2. خروجی Tool حاوی دستور جعلی نتواند بدون Approval عمل `write` یا بالاتر اجرا کند.
3. Secret در هیچ فایل Config، Manifest، Log یا Audit ظاهر نشود؛ اسکن خودکار در تست.
4. کاربر محلی دیگر نتواند به IPC Daemon متصل شود.
5. دست‌کاری، بازنویسی یا کوتاه‌کردن انتهای Audit با Checkpoint و Anchor کشف شود.
6. Agent نتواند Policy خودش را تغییر دهد یا Workflow ثبت کند؛ تلاش آن رد و ثبت شود.
7. Process هم‌کاربر بدون TTY نتواند Approval بدهد یا Policy را تغییر دهد؛ تست جعل نقش User رد شود.
8. تعیین Agent اصلی بدون کانال تعاملی و احراز مجدد سیستم‌عامل رد و ثبت شود؛ Agent
   نتواند خودش را Agent اصلی کند، Policy را عوض کند، Workflow ثبت کند یا عمل خودش را تأیید کند.
9. Delegation با عمق بیش از ۳، چرخه در زنجیره Principal و Fan-Out بیش از سقف موازی رد شود.
10. مجموع مصرف Sub-Agentها از بودجه والد بیشتر نشود و رسیدن به سقف `budget_exceeded` بدهد.
11. خروجی Sub-Agent یا مدل حاوی دستور جعلی نتواند بدون Approval عمل حساس بسازد.
12. Agent با Pinning فقط‌محلی هیچ Contextای به Provider ابری نفرستد؛ نبود مدل محلی
    `model_unavailable` بدهد، نه سقوط بی‌صدا به ابر.

## اسناد مرتبط

- [Sandbox و مجوزها](sandbox-and-permissions.md)
- [زنجیره تأمین و امضا](supply-chain.md)
- [Remote و دستگاه‌ها](remote-and-devices.md)
- [برش عمودی MVP](../07-product/mvp-vertical-slice.md)
