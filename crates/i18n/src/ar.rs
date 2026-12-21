//! Arabic (partial): the core surfaces are translated; every other key falls back to
//! English explicitly via `..EN` until the full Arabic translation lands. This is the
//! Phase 1 Arabic proof — no silent blanks, and no claim of a complete translation.

use super::{EN, Strings};

pub static AR: Strings = Strings {
    // Sections of the narrow sidebar.
    section_tasks: "المهام",
    section_calendar: "التقويم",
    section_habits: "العادات",
    section_pomodoro: "التركيز",
    section_search: "بحث",
    section_matrix: "مصفوفة أيزنهاور",
    section_countdown: "العدّ التنازلي",
    section_things: "الأشياء",
    section_life_clock: "ساعة الحياة",
    section_horizons: "الآفاق",
    // Smart lists and sidebar surfaces.
    inbox: "الوارد",
    today: "اليوم",
    tomorrow: "غدًا",
    next_7_days: "الأيام السبعة القادمة",
    next_7_days_short: "الأيام السبعة القادمة",
    smart_all_tasks: "كل المهام",
    completed: "المكتملة",
    trash: "المهملات",
    trash_is_empty: "المهملات فارغة",
    archive_list: "أرشفة",
    archived_lists: "المشاريع المؤرشفة",
    lists: "المشاريع",
    add_list: "إضافة مشروع",
    group_pinned: "المثبّتة",
    group_overdue: "المتأخرة",
    no_tasks_today: "لا مهام اليوم",
    // Adding and searching.
    add_task: "إضافة مهمة",
    add_task_to: "إضافة مهمة إلى \"{list}\"",
    global_quick_add: "إضافة سريعة",
    search_placeholder: "البحث في المهام",
    // Settings.
    settings: "الإعدادات",
    language: "اللغة",
    autostart: "التشغيل تلقائيًا مع Windows",
    // Task detail basics.
    due_date: "تاريخ الاستحقاق",
    date_tab: "التاريخ",
    priority_high: "عالية",
    priority_medium: "متوسطة",
    priority_low: "منخفضة",
    priority_none: "بلا أولوية",
    tags: "الوسوم",
    add_tags: "إضافة وسوم",
    add_subtask: "إضافة مهمة فرعية",
    notes_placeholder: "اكتب شيئًا",
    comments: "التعليقات",
    write_comment: "اكتب تعليقًا",
    attachment: "مرفق",
    upload_attachment: "رفع مرفق",
    // Common actions.
    edit: "تحرير",
    delete: "حذف",
    cancel: "إلغاء",
    save: "حفظ",
    close: "إغلاق",
    confirm: "تأكيد",
    // Feature list; item 6 must match `section_horizons` (checked by tests).
    feature_items: [
        ("التقويم", "إدارة مهامك من عروض التقويم."),
        ("مصفوفة أيزنهاور", "التركيز على المهم والعاجل."),
        ("متتبع العادات", "بناء عادة ومتابعتها."),
        (
            "بومودورو",
            "استخدام مؤقّت بومودورو أو ساعة الإيقاف للحفاظ على التركيز.",
        ),
        ("العدّ التنازلي", "تذكّر كل يوم مميز."),
        (
            "ساعة الحياة",
            "مشاهدة الوقت يتدفق بين الماضي والمستقبل، وعمرك لحظة بلحظة.",
        ),
        (
            "الآفاق",
            "التخطيط عبر اليوم والأسبوع والشهر والسنة والحياة في عرض واحد.",
        ),
    ],
    ..EN
};
