# زمینه سیستم

**هدف این سند:** نمایش Veytron در میان کاربر، سیستم‌عامل، Toolها و سامانه‌های بیرونی.
**وضعیت:** Baseline v3.2 — 2026-12-25

## ۱. نمای کلی

```text
                    ┌──────────────────────────────────┐
   User ── CLI ───► │  Principal احرازشده              │
   درخواست کاربر ──► │        Veytron Daemon            │
   Trigger:         │  Executor · Policy · Audit       │
   Schedule/Event ─►│  Registry · Agent Registry       │
                    │  Catalog · Store                 │
                    └──┬──────┬──────┬──────┬──────────┘
                       │      │      │      │
                 Built-in  Process MCP    Agentها
                   Tool      Host  Adapter  (agent.run)
                       │      │      │      │
                  سیستم‌عامل Toolهای MCP   Agent اصلیِ
                  و Keychain چندزبانه Serverها تعیین‌شده توسط
                                                کاربر + زیر-Agentها
                    مدل‌ها: Capabilityهای llm.* با چند Provider
                    (ابری OpenAI-compatible، Ollama محلی و دیگران)
```

Daemon تنها نقطه ورود اجراست. هیچ Principalای مستقیم با Provider حرف نمی‌زند و Schedule و Event فقط Trigger Sourceاند.

**Agent اصلی (Main Agent) داخلیِ Core نیست.** کاربر چند Agent را ثبت/معرفی می‌کند و دقیقاً یکی از آن‌ها را به‌عنوان Agent اصلی تعیین می‌کند (`main_agent_id`؛ صفر یا یک Agent اصلی). Agent اصلی درخواست‌های کاربر را به‌صورت پیش‌فرض دریافت و Agentهای دیگر، مدل‌ها و Toolها را ارکستره می‌کند، اما امتیازهایش Grantهای محدود و ثبت‌شده‌اند، نه دور زدن Policy. تعیین یا تعویض Agent اصلی فقط توسط کاربر، از کانال تعاملی و با احراز هویت مجدد سیستم‌عامل (OS re-auth) انجام و در Audit ثبت می‌شود و هر زمان قابل تعویض است. اگر هیچ Agent اصلی‌ای تعیین نشده باشد، Runtime قطعی (Schedule، Workflow و اجرای مستقیم Capability) بدون هیچ Agentای کامل کار می‌کند؛ LLM-optional بودن حفظ می‌شود. اگر Agent اصلی در دسترس نباشد، درخواست‌های کاربر صف‌بندی یا با خطای ساخت‌یافته رد می‌شوند و Scheduleها و Workflowها بدون اثر ادامه می‌یابند؛ کاربر می‌تواند Agent جایگزین (Fallback) هم تعیین کند.

## ۲. کنشگرهای بیرونی

| کنشگر | نقش | سطح اعتماد |
|---|---|---|
| User | مالک سیستم؛ Policy را تعیین و Approval می‌دهد | کامل |
| Agent اصلی (تعیین‌شده توسط کاربر) | دریافت پیش‌فرض درخواست کاربر؛ ارکستراسیون زیر-Agentها، مدل‌ها و Toolها از Catalog | محدود؛ Grant محدود، نه دور زدن Policy؛ نمی‌تواند Policy را عوض کند، خودش یا دیگری را Agent اصلی کند، Workflow ثبت کند (فقط پیش‌نویس برای تأیید کاربر) یا اقدام خودش را تأیید کند |
| زیر-Agent (Sub-Agent) | Agent ثبت‌شده‌ای که از مسیر `agent.run` به آن واگذاری (Delegation) می‌شود | محدودتر؛ Policy آن اشتراک Policy واگذارکننده و خودش است، هرگز سست‌تر نیست |
| مدل زبانی / Provider مدل | ارائه Capabilityهای `llm.*` (`llm.chat`، `llm.embed`، `llm.vision`، `llm.transcribe`)؛ چند Provider هم‌زمان | نامطمئن نسبت به داده ارسالی؛ کلیدش در Keychain است و هرگز وارد Context نمی‌شود |
| Tool شخص ثالث | ارائه Capability در Process جدا | بر اساس امضا و Grant |
| MCP Server | Provider از طریق آداپتور | نامطمئن پیش‌فرض؛ Annotation آن ورودی امنیتی نیست |
| سامانه شبکه‌ای | مقصد عمل external از طریق Tool | بی‌اعتماد؛ خروجی‌اش داده است |
| سیستم‌عامل | Keychain، محدودیت منابع، IPC امن | زیرساخت مورد اعتماد |

## ۳. مرزهای اعتماد

سه مرز اعتماد صریح وجود دارد و هر عبور از آن‌ها قاعده دارد:

| مرز | عبور | کنترل |
|---|---|---|
| Principal به Executor | درخواست Invocation | احراز توکن Session و PID همتا، Policy، Approval، ژورنال |
| Process هم‌کاربر به IPC | تلاش برای جعل User یا Approval | توکن Session، Approval فقط تعاملی؛ ریسک باقی‌مانده هم‌کاربر صریح است |
| Executor به Provider | اجرای Capability | Grant مسیر و شبکه، سقف منابع، Timeout |
| بیرون به داخل | خروجی Tool، Event، پاسخ سامانه | داده محسوب می‌شود، هرگز دستور نیست |
| تعیین Agent اصلی | نوشتن `main_agent_id` | فقط کاربر، کانال تعاملی + OS re-auth، ثبت در Audit؛ هیچ Agentای خودش را تعیین نمی‌کند |
| واگذاری Agent به Agent | فراخوانی `agent.run` با زیربودجه | سقف عمق ۳، تشخیص چرخه، سقف واگذاری موازی، Policy اشتراکی، زنجیره Principal در ژورنال |
| Executor به Provider مدل | درخواست `llm.*` | مسیریابی قطعی و ثبت‌شده بر اساس Trait اعلام‌شده؛ امکان پین‌کردن Local-only؛ Secret هرگز در Context نیست |

مرز چهارم آینده، Remote است: درخواست راه دور هم از همان مرز اول عبور می‌کند
و Policy محلی را دور نمی‌زند.

## ۴. رابط‌های بیرونی

| رابط | مصرف‌کننده | قرارداد |
|---|---|---|
| CLI | User تعاملی و اسکریپت‌ها | خواندن برای اسکریپت مجاز؛ تغییر Policy و Approval و ثبت Workflow در حالت غیرتعاملی ممنوع |
| Runtime API محلی | CLI و UI آینده | IPC نسخه‌بندی‌شده روی سوکت یا Named Pipe |
| پروتکل بومی Tool | Toolهای Long-lived | Length-Delimited JSON با Handshake نسخه |
| MCP Client | MCP Serverها | پروتکل MCP از طریق `rmcp` |
| فایل Manifest | سازنده Tool | Schema عمومی و امضای minisign |
| Manifest Agent | کاربر / سازنده Agent | شناسه، نام نمایشی، اتصال مدل (Model Binding)، ارجاع System Prompt، مجموعه Capability مجاز، سقف بودجه و حقوق واگذاری |
| پروتکل بومی Agent | Agent خارجی | همان پروتکل بومی، به‌عنوان Provider قابلیت `agent.run`؛ Process خارجی مثل Tool در Sandbox اجرا می‌شود |
| API Provider مدل | Providerهای `llm.*` | فقط خروجی، فقط از مسیر Provider مدل؛ ابری OpenAI-compatible، Ollama محلی یا دیگران |

هیچ رابط شبکه‌ای شنونده در نسخه اول وجود ندارد. Daemon فقط روی IPC محلی با ACL کاربر جاری گوش می‌دهد و هر Session با توکن ۲۵۶‌بیتی و بررسی PID همتا احراز می‌شود؛ اتصال خروجی برای Capability خارجی و Update وجود دارد و در مدل تهدید ثبت شده است.

## ۵. داده‌های ورودی و خروجی

| داده | جهت | محل نگهداری |
|---|---|---|
| Manifest و Package Tool | ورود | Registry و پوشه نصب با هش و امضا |
| Event فعالیت و سیستم | ورود | ژورنال Event در SQLite |
| درخواست Invocation | ورود | ژورنال اجرا |
| گزارش و خروجی Workflow | خروج | مقصدی که Grant دارد |
| Secret | ورود از Keychain | تحویل از IPC احرازشده یا FD به Process مقصد؛ نه Environment پیش‌فرض |
| Backup | خروج و ورود | فایل پشتیبان با Manifest و هش |
| Manifest Agent و `main_agent_id` | ورود و نگهداری | Agent Registry در Store؛ تغییر تعیین فقط با OS re-auth و Audit |
| درخواست و پاسخ مدل (`llm.*`) | خروج و ورود از Provider مدل | ژورنال فقط Hash و Metadata و حساب هزینه/توکن؛ کلید مدل در Keychain و بیرون از Context |

## ۶. وابستگی‌های سیستم‌عامل

| نیاز | Windows | Linux | macOS |
|---|---|---|---|
| IPC محلی | Named Pipe با ACL کاربر | Unix Socket با مجوز فایل | Unix Socket با مجوز فایل |
| محدودیت و ایزوله‌سازی | AppContainer برای Tool شخص ثالث و Job Object برای منابع | Landlock مبنا و Namespace و cgroups v2 وقتی در دسترس‌اند | برای باینری دلخواه ادعای Sandbox فایل‌سیستم وجود ندارد |
| کشتن درخت Process | Job Object | Process Group و cgroup | Process Group |
| Secret | Credential Manager | Secret Service | Keychain |
| شروع خودکار | Task Scheduler کاربر | systemd user unit | LaunchAgent کاربر |

نبود هر وابستگی رفتار روشن دارد، نه سکوت: برای هر سازوکار از پیش مشخص است نبودنش یعنی رد نصب یا اجرا، یا ادامه با هشدار و ثبت سطح واقعی ایزوله‌سازی در ژورنال و Doctor. نبود Keychain در حالت Headless خطای صریح است و Secret روی دیسک جایگزین نمی‌شود.

## ۷. سناریوهای زمینه

**اجرای دستی:** User از CLI یک Capability صدا می‌زند؛ Policy بررسی، Provider انتخاب،
اجرا و ژورنال ثبت می‌شود.

**اجرای زمان‌بندی‌شده:** Schedule با `occurrence_id` یکتا در منطقه زمانی خودش بیدار می‌شود؛ اگر سیستم خواب
بوده، سیاست اجرای از دست‌رفته تعیین می‌کند اجرا شود یا رد شود و هر دو حالت ثبت می‌شوند.

**اجرای Agent اصلی:** درخواست کاربر به Agent اصلیِ تعیین‌شده توسط کاربر می‌رسد؛ او از Catalog (شامل Agentهای دیگر به‌عنوان Providerهای `agent.run`، Toolها و Capabilityهای مدل `llm.*`) انتخاب و با زیربودجه واگذاری می‌کند. هر گام دقیقاً مثل بقیه از Policy می‌گذرد، زنجیره Principal (`user -> main -> sub -> tool`) با شناسه همبستگی در ژورنال ثبت می‌شود و خروجی Tool برایش داده است، نه دستور پنهان.

**بدون Agent اصلی:** هیچ Agentای تعیین نشده است؛ Schedule، Workflow و اجرای مستقیم Capability قطعی و کامل کار می‌کنند و فقط مسیر درخواست مدل‌محور وجود ندارد.

**Agent اصلی در دسترس نیست:** درخواست کاربر صف‌بندی یا با خطای ساخت‌یافته (`agent_unavailable`) تمام می‌شود؛ Scheduleها و Workflowهای قطعی بدون اثر ادامه می‌یابند و در صورت تعیین Fallback توسط کاربر، درخواست به آن می‌رود.

**شکست Provider:** Process می‌میرد؛ Lifecycle به Failed می‌رود، Backoff و Circuit Breaker
Restart را کنترل می‌کنند و Invocation در جریان با خطای ساخت‌یافته تمام می‌شود.

## ۸. محدودیت‌های زمینه

- یک کاربر و یک ماشین در نسخه اول؛ رکوردها از روز اول Owner و Device دارند.
- شبکه فرض دائمی نیست؛ قطع شبکه فقط Capabilityهای external را متأثر می‌کند.
- ساعت سیستم ممکن است بپرد؛ تایمرهای بازه‌ای Monotonic و Scheduleها دیواری‌اند.
- دیسک ممکن است پر شود؛ ژورنال و Blob سقف و سیاست چرخش دارند.

## ۹. معیار پذیرش زمینه

| آزمون | انتظار |
|---|---|
| قطع شبکه | فقط Capability خارجی متأثر شود |
| بستن CLI وسط اجرا | Daemon و ژورنال سالم بمانند |
| Tool با Grant ناکافی | رد شدن با دلیل روشن و ثبت در ژورنال |
| نبود Keychain در دسترس | خطای صریح، نه اجرای بدون Secret |
| ساعت سیستم بپرد یا DST تکرار شود | همان `occurrence_id` دوباره اجرا نشود |
| هیچ Agent اصلی‌ای تعیین نشده | Runtime قطعی (Schedule/Workflow/اجرای مستقیم) کامل کار کند |
| Agent اصلی از دسترس خارج شود | درخواست کاربر صف یا خطای ساخت‌یافته؛ Scheduleها بی‌اثر ادامه یابند |
| Agent تلاش کند خودش را Agent اصلی کند | رد و ثبت در Audit؛ تعیین فقط کاربر + OS re-auth |

این آزمون‌ها در تست یکپارچگی MVP حضور دارند و نتیجه‌شان بخشی از
تعریف تمام‌شده بودن برش عمودی است.

## اسناد مرتبط

- [چشم‌انداز](../00-overview/vision.md)
- [اصول و Invariantها](../00-overview/principles-and-invariants.md)
- [مدل کامپوننت‌ها](component-model.md)
- [جریان داده](data-flow.md)
- [توپولوژی استقرار](deployment-topology.md)
