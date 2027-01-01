use crate::settings_store::AppSettings;
pub const GROUPS: [&str; 10] = [
    "外观与布局",
    "性能与功耗",
    "任务栏与托盘",
    "启动与快捷键",
    "配额与预警",
    "数据与存储",
    "多节点同步",
    "AI 只读访问",
    "开发者与诊断",
    "备份与更新",
];
pub enum Control {
    Options {
        labels: &'static [&'static str],
        selected: fn(&AppSettings) -> Option<usize>,
        apply: fn(&mut AppSettings, usize),
    },
    Custom,
}
pub struct Item {
    pub group: usize,
    pub id: &'static str,
    pub title: &'static str,
    pub keywords: &'static str,
    pub summary: &'static str,
    pub control: Control,
}
macro_rules! options {
    ($group:ident.$field:ident, $($label:literal => $value:literal),+) => {
        Control::Options {
            labels: &[$($label),+],
            selected: |s| [$(s.$group.$field == $value),+].iter().position(|b| *b),
            apply: |s, i| s.$group.$field = [$($value),+][i].into(),
        }
    };
}
macro_rules! item {
    ($group:expr,$id:expr,$title:expr,$keywords:expr,$summary:expr,$control:expr) => {
        Item {
            group: $group,
            id: $id,
            title: $title,
            keywords: $keywords,
            summary: $summary,
            control: $control,
        }
    };
}
pub static ITEMS: &[Item] = &[
    item!(
        0,
        "mica",
        "窗口背景",
        "Mica 纯色 纯色 Mica",
        "切换窗口背景",
        options!(appearance.mica,"纯色"=>false,"Mica"=>true)
    ),
    item!(
        0,
        "pool_aliases",
        "池显示名称",
        "名称 别名 龙娘 哈基米 大小姐 OpenAI Google Claude",
        "自定义概况、走势与任务栏中的池名称，留空沿用原名。",
        Control::Custom
    ),
    item!(
        0,
        "kpi_density",
        "默认 KPI 概况",
        "密度 展开 胶囊 隐藏",
        "调整概况占用的高度",
        options!(appearance.kpi_density,"展开"=>"normal","胶囊"=>"compact","隐藏"=>"hidden")
    ),
    item!(
        0,
        "default_quota_view",
        "默认走势视图",
        "图表 叠加 分桶 热力图",
        "下次启动时显示的走势",
        options!(appearance.default_quota_view,"分桶"=>"buckets","叠加"=>"overlay","热力图"=>"heatmap")
    ),
    item!(
        0,
        "default_hours",
        "默认时间窗",
        "历史 6h 24h 7d",
        "热力图至少显示 7 天",
        options!(appearance.default_hours,"6h"=>6u16,"24h"=>24u16,"7d"=>168u16)
    ),
    item!(
        0,
        "show_breakdown_default",
        "默认展开明细",
        "详情 关 开",
        "启动时显示明细面板",
        options!(appearance.show_breakdown_default,"关"=>false,"开"=>true)
    ),
    item!(
        0,
        "wand_style",
        "游标手感",
        "水阻 水面浮窗 零滞后 二阶阻尼 双准星 拉绳碰撞 一欧滤波 拖尾弹感 磁吸卡位",
        "图表指针与浮窗",
        Control::Custom
    ),
    item!(
        1,
        "render_mode",
        "渲染节奏",
        "200Hz 60Hz FPS 流畅 200Hz 均衡 60Hz 省电 关闭",
        "调整图表帧率",
        options!(performance.render_mode,"流畅 200Hz"=>"fluid","均衡 60Hz"=>"balanced","省电"=>"eco","关闭"=>"off")
    ),
    item!(
        1,
        "custom_cursor",
        "鼠标光标",
        "自绘精密光标 系统原生光标 鼠标 指针 cursor",
        "省电或关闭时自动使用系统光标",
        options!(performance.custom_cursor,"自绘精密光标"=>true,"系统原生光标"=>false)
    ),
    item!(
        1,
        "reduce_motion",
        "减弱动效",
        "动画 关 开",
        "停止游标惯性与过渡动画",
        options!(performance.reduce_motion,"关"=>false,"开"=>true)
    ),
    item!(
        1,
        "fg_refresh_sec",
        "前台刷新间隔",
        "实时 1s 2s 5s 10s",
        "窗口可见时的实时采样频率",
        options!(performance.fg_refresh_sec,"1s"=>1u64,"2s"=>2u64,"5s"=>5u64,"10s"=>10u64)
    ),
    item!(
        1,
        "bg_refresh_sec",
        "后台刷新间隔",
        "采样 5s 10s 30s 60s",
        "后台或省电模式下的实时采样频率",
        options!(performance.bg_refresh_sec,"5s"=>5u64,"10s"=>10u64,"30s"=>30u64,"60s"=>60u64)
    ),
    item!(
        1,
        "idle_trim_minutes",
        "隐藏自动释放内存",
        "空闲 关闭 1m 10m 30m",
        "隐藏后释放缓存的等待时间",
        options!(performance.idle_trim_minutes,"关闭"=>0u64,"1m"=>1u64,"10m"=>10u64,"30m"=>30u64)
    ),
    item!(
        1,
        "pause_on_hide_lock",
        "隐藏或锁屏停绘",
        "暂停 关 开",
        "不可见时暂停刷新",
        options!(performance.pause_on_hide_lock,"关"=>false,"开"=>true)
    ),
    item!(
        1,
        "hardware_accel",
        "硬件加速",
        "GPU WARP 关 开",
        "重启后生效",
        options!(performance.hardware_accel,"关"=>false,"开"=>true)
    ),
    item!(
        1,
        "gpu_preference",
        "渲染 GPU 偏好",
        "硬件 显卡 自动 集显 独显 WARP",
        "本机偏好，不随便携文件迁移",
        options!(performance.gpu_preference,"自动"=>"auto","集显"=>"igpu","独显"=>"dgpu","WARP"=>"warp")
    ),
    item!(
        1,
        "eco",
        "EcoQoS 能效调度",
        "eco qos",
        "实时写入后端进程",
        Control::Custom
    ),
    item!(
        2,
        "engine",
        "嵌入引擎",
        "deskband 原生分层 DeskBand 兼容 纯托盘",
        "切换任务栏引擎",
        options!(taskbar_tray.engine,"原生分层子窗口"=>"native_layered","DeskBand 兼容模式"=>"deskband_compat","纯托盘模式"=>"tray_only")
    ),
    item!(
        2,
        "style",
        "视觉风格",
        "T3 原版液态卡片 纯文字极简省电 T3",
        "切换任务栏样式",
        options!(taskbar_tray.style,"原版液态卡片"=>"card","纯文字极简省电 T3"=>"pure_text_eco")
    ),
    item!(
        2,
        "placement",
        "任务栏位置",
        "右侧托盘旁 开始左侧 最左侧",
        "选择任务栏条的停靠位置",
        options!(taskbar_tray.placement,"右侧托盘旁"=>"right","开始左侧"=>"left_start","最左侧"=>"left_edge")
    ),
    item!(
        2,
        "compression_tier",
        "自适应压缩档位",
        "宽度 自动 详细 紧凑 堆叠 迷你 图标",
        "任务栏空间不足时的布局偏好",
        options!(taskbar_tray.compression_tier,"自动"=>"auto","详细"=>"wide","紧凑"=>"medium","堆叠"=>"narrow","迷你"=>"mini","图标"=>"minimal")
    ),
    item!(
        2,
        "tray_style",
        "托盘图标样式",
        "百分比 图标 状态点 进度条",
        "通知区域显示偏好",
        options!(taskbar_tray.tray_style,"图标"=>"icon","数字%"=>"pct","迷你条"=>"bar","状态点"=>"status_dot")
    ),
    item!(
        2,
        "tray_hover_card",
        "托盘悬停卡片",
        "鼠标 关 开",
        "悬停时显示额度详情",
        options!(taskbar_tray.tray_hover_card,"关"=>false,"开"=>true)
    ),
    item!(
        2,
        "close_to_tray",
        "关闭最小化到托盘",
        "退出 关 开",
        "保存关闭窗口行为偏好",
        options!(taskbar_tray.close_to_tray,"关"=>false,"开"=>true)
    ),
    item!(
        2,
        "floating_bar",
        "桌面悬浮条",
        "浮动 关 开",
        "保存桌面悬浮条偏好",
        options!(taskbar_tray.floating_bar,"关"=>false,"开"=>true)
    ),
    item!(
        2,
        "floating_click_through",
        "鼠标穿透",
        "鼠标 Ctrl 拖动 关 开",
        "按住 Ctrl 并将指针移到浮条上可临时操作",
        options!(taskbar_tray.floating_click_through,"关"=>false,"开"=>true)
    ),
    item!(
        2,
        "floating_topmost",
        "窗口置顶",
        "桌面 窗口 关 开",
        "让浮条保持在普通窗口上方",
        options!(taskbar_tray.floating_topmost,"关"=>false,"开"=>true)
    ),
    item!(
        2,
        "preview",
        "任务栏与托盘预览",
        "跳转",
        "查看各宽度下的实时额度",
        Control::Custom
    ),
    item!(
        3,
        "autostart",
        "开机自动启动",
        "登录 关 开",
        "仅保存在本机",
        options!(startup_shortcuts.autostart,"关"=>false,"开"=>true)
    ),
    item!(
        3,
        "start_hidden",
        "静默启动进托盘",
        "隐藏 关 开",
        "保存启动时的窗口偏好",
        options!(startup_shortcuts.start_hidden,"关"=>false,"开"=>true)
    ),
    item!(
        3,
        "remember_window_bounds",
        "记住窗口尺寸位置",
        "大小 关 开",
        "仅保存在本机",
        options!(startup_shortcuts.remember_window_bounds,"关"=>false,"开"=>true)
    ),
    item!(
        3,
        "hotkey",
        "全局呼出快捷键",
        "Ctrl Alt Q",
        "快捷键预览，本页不会注册系统按键",
        Control::Custom
    ),
    item!(
        4,
        "reset_radar",
        "重置预告监控",
        "雷达 nextreset geminiradar codexradar state.json RSS JSON 预告刷新",
        "默认关闭。内置模式由本机节点定时访问所选公开源和已保存的自定义源，与个人额度无关。本地模式仅读取 state.json，零联网。",
        Control::Custom
    ),
    item!(
        4,
        "onboarding",
        "首次引导",
        "重新打开首次引导 任务栏 重置预告",
        "重新选择任务栏外观。跳过或不勾选会保留节点当前设置。",
        Control::Custom
    ),
    item!(
        4,
        "pace",
        "消耗预测窗口",
        "预测线 窗口大小 自定义窗口 灵敏度 速率 续航 1分钟 5分钟 15分钟 30分钟 1小时 6小时 1m 5m 15m 30m 1h 6h pace forecast ETA 60s 300s 900s 1800s 3600s 21600s",
        "全部泳道的实线预测、续航和配速使用此窗口。长期趋势虚线独立计算。",
        Control::Custom
    ),
    item!(
        4,
        "claude",
        "Claude 100% 最小探活",
        "周期",
        "实时写入后端",
        Control::Custom
    ),
    item!(
        4,
        "remaining_warn_pct",
        "剩余预警阈值",
        "警告 10% 20% 30%",
        "池剩余额度低于此值时预警",
        options!(quota_alerts.remaining_warn_pct,"10%"=>10.0,"20%"=>20.0,"30%"=>30.0)
    ),
    item!(
        4,
        "remaining_crit_pct",
        "严重剩余阈值",
        "告急 2% 5% 10%",
        "池剩余额度严重不足",
        options!(quota_alerts.remaining_crit_pct,"2%"=>2.0,"5%"=>5.0,"10%"=>10.0)
    ),
    item!(
        4,
        "credits_warn_cr",
        "余额预警阈值",
        "credits 100 500 1000",
        "以 cr 计量",
        options!(quota_alerts.credits_warn_cr,"100"=>100.0,"500"=>500.0,"1000"=>1000.0)
    ),
    item!(
        4,
        "alert_before_credits",
        "余额打穿前预警",
        "credits 关 开",
        "切换余额计费前提醒",
        options!(quota_alerts.alert_before_credits,"关"=>false,"开"=>true)
    ),
    item!(
        4,
        "alert_unlinked_burst",
        "未关联突发提醒",
        "异常 关 开",
        "关注未关联用量突增",
        options!(quota_alerts.alert_unlinked_burst,"关"=>false,"开"=>true)
    ),
    item!(
        4,
        "alert_model_drift",
        "模型漂移提醒",
        "拟合 关 开",
        "关注模型误差变化",
        options!(quota_alerts.alert_model_drift,"关"=>false,"开"=>true)
    ),
    item!(
        4,
        "show_credits_equiv_pct",
        "余额折合 %",
        "credits 关 开",
        "显示余额对应的额度百分比",
        options!(quota_alerts.show_credits_equiv_pct,"关"=>false,"开"=>true)
    ),
    item!(
        4,
        "binding_cap_projection",
        "周池 Binding Cap 投影",
        "上限 关 开",
        "显示周池约束下的投影",
        options!(quota_alerts.binding_cap_projection,"关"=>false,"开"=>true)
    ),
    item!(
        5,
        "wal",
        "WAL 与归档压缩大小",
        "磁盘",
        "当前节点占用",
        Control::Custom
    ),
    item!(
        5,
        "retention_days",
        "历史保留天数",
        "清理 30 天 90 天 永久",
        "本地保留策略偏好",
        options!(storage_data.retention_days,"30 天"=>30u32,"90 天"=>90u32,"永久"=>0u32)
    ),
    item!(
        5,
        "export_format",
        "数据导出格式",
        "JSON CSV JSON CSV",
        "历史数据格式偏好",
        options!(storage_data.export_format,"JSON"=>"json","CSV"=>"csv")
    ),
    item!(
        5,
        "dir",
        "本机数据目录",
        "路径",
        "只读，不随便携文件迁移",
        Control::Custom
    ),
    item!(
        6,
        "mesh",
        "节点角色与加密",
        "链路 同步模式",
        "查看当前节点及对等链路",
        Control::Custom
    ),
    item!(
        7,
        "local_mcp_enabled",
        "本机只读 MCP",
        "AI 访问 关 开",
        "仅保存本机访问偏好，默认关闭",
        options!(ai_mcp.local_mcp_enabled,"关"=>false,"开"=>true)
    ),
    item!(
        7,
        "pipe",
        "复制 MCP 配置片段",
        "AI访问 Named Pipe",
        "同用户命名管道预览",
        Control::Custom
    ),
    item!(
        8,
        "dev_mode",
        "开发者模式",
        "Ctrl Shift D",
        "Ctrl+Shift+D 切换诊断入口",
        Control::Custom
    ),
    item!(
        8,
        "dev_hud",
        "右侧 FPS HUD",
        "帧率",
        "在额度和诊断页显示",
        Control::Custom
    ),
    item!(
        8,
        "stall_watchdog_ms",
        "UI 卡顿看门狗",
        "阻塞 stall 500 ms 1000 ms 2000 ms 5000 ms",
        "记录超过阈值的界面操作",
        options!(developer.stall_watchdog_ms,"500 ms"=>500u64,"1000 ms"=>1000u64,"2000 ms"=>2000u64,"5000 ms"=>5000u64)
    ),
    item!(
        8,
        "crash_guard_enabled",
        "图形崩溃启动自救",
        "GPU WARP 关 开",
        "下次启动时检查未完成的首帧",
        options!(developer.crash_guard_enabled,"关"=>false,"开"=>true)
    ),
    item!(
        8,
        "diagnostics",
        "运行诊断",
        "跳转",
        "查看实时事件与诊断包",
        Control::Custom
    ),
    item!(
        9,
        "updater",
        "软件更新",
        "检查更新 更新通道 稳定版 测试版 beta stable update ed25519 签名 自定义镜像源 自动检查 后台静默检查更新 检查间隔 跳过版本 下载 重启 升级 发行说明",
        "仅安装通过官方签名和完整性校验的版本",
        Control::Custom
    ),
    item!(
        9,
        "export",
        "导出便携 JSON",
        "剪贴板 文件",
        "排除显卡、启动、窗口位置、目录和 MCP 权限",
        Control::Custom
    ),
    item!(
        9,
        "import",
        "从剪贴板导入 JSON",
        "迁移",
        "替换便携偏好并保留本机选项，最大 4 MiB",
        Control::Custom
    ),
    item!(
        9,
        "reset",
        "恢复默认设置",
        "重置",
        "重置客户端全部偏好，保留后端配置",
        Control::Custom
    ),
    item!(
        9,
        "version",
        "版本与协议",
        "MIT Apache-2.0",
        concat!(
            "Quota Node · ",
            env!("CARGO_PKG_VERSION"),
            " · MIT OR Apache-2.0"
        ),
        Control::Custom
    ),
];
pub fn search(query: &str) -> Vec<&'static Item> {
    let lower = query.to_lowercase();
    ITEMS
        .iter()
        .filter(|i| {
            if lower.trim().is_empty() {
                return true;
            }
            let text = format!(
                "{} {} {} {} {}",
                GROUPS[i.group], i.title, i.keywords, i.summary, i.id
            )
            .to_lowercase();
            let shadow: String = text.split_whitespace().collect();
            lower
                .split_whitespace()
                .all(|token| text.contains(token) || shadow.contains(token))
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn update_controls_are_searchable() {
        for q in [
            "更新",
            "检查更新",
            "通道",
            "稳定版",
            "测试版",
            "beta",
            "stable",
            "update",
            "ed25519",
            "签名",
            "镜像",
            "自动检查",
        ] {
            assert!(search(q).iter().any(|i| i.id == "updater"), "{q}");
        }
    }
    #[test]
    fn queries() {
        for (q, id) in [
            ("消耗预测 窗口大小", "pace"),
            ("预测线 自定义窗口", "pace"),
            ("15分钟 30分钟", "pace"),
            ("别名 Claude", "pool_aliases"),
            ("重置预告", "reset_radar"),
            ("雷达", "reset_radar"),
            ("nextreset", "reset_radar"),
            ("state.json", "reset_radar"),
            ("首次引导", "onboarding"),
            ("AI访问", "local_mcp_enabled"),
            ("eco qos", "eco"),
            ("性能 ECOqos", "eco"),
            ("导入", "import"),
            ("水阻", "wand_style"),
            ("系统原生光标", "custom_cursor"),
            ("看门狗", "stall_watchdog_ms"),
            ("200hz", "render_mode"),
        ] {
            assert!(search(q).iter().any(|i| i.id == id), "{q}");
        }
        assert!(search("水阻 看门狗").is_empty());
    }
    #[test]
    fn all_groups_have_unique_items() {
        let mut ids = std::collections::HashSet::new();
        for i in ITEMS {
            assert!(ids.insert(i.id));
            assert!(i.group < GROUPS.len());
        }
        for group in 0..10 {
            assert!(ITEMS.iter().any(|i| i.group == group));
        }
    }
    #[test]
    fn options_roundtrip() {
        for item in ITEMS {
            if let Control::Options {
                labels,
                selected,
                apply,
            } = item.control
            {
                let mut prefs = AppSettings::default();
                assert!(selected(&prefs).is_some());
                for i in 0..labels.len() {
                    apply(&mut prefs, i);
                    assert_eq!(selected(&prefs), Some(i));
                }
            }
        }
    }
}
