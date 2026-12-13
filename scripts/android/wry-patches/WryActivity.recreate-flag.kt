/* 片段：插入到 wry 0.57.1 生成的 WryActivity 类体内（var id: Int = 0 之后）。
   本文件不参与编译，只被 scripts/patch-android-wry.mjs 读取后写进生成目录；这段说明块在注入前会被剥掉。
   缩进与 wry 模板保持一致（类成员 4 空格）。 */

    // ==== hguox-wry-patch A7 / 上游 #647：重建期间保住 Rust 侧窗口状态 ====
    // tao/wry 在 onDestroy 里看 isChangingConfigurations() 判断「是不是配置变更」：是就保留
    // WEBVIEW_ATTRIBUTES 与窗口上下文。渲染进程崩溃后我们主动 recreate()，必须让它以为这是配置变更，
    // 新的 RustWebView 才能带着原来的窗口属性重建出来。
    @Volatile
    internal var hguoxRecreatingForRenderLoss: Boolean = false

    override fun isChangingConfigurations(): Boolean {
        return (hguoxRecreatingForRenderLoss && !isFinishing) || super.isChangingConfigurations()
    }
