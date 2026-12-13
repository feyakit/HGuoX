/* 片段：插入到 wry 0.57.1 生成的 RustWebViewClient 类体内（onReceivedError 之后）。
   本文件不参与编译，只被 scripts/patch-android-wry.mjs 读取后写进生成目录；这段说明块在注入前会被剥掉。
   缩进与 wry 模板保持一致（类成员 4 空格）。 */

    // ==== hguox-wry-patch A7 / 上游 #647：渲染进程死亡恢复 ====
    // wry 0.57.1 生成的 RustWebViewClient 没有覆写 onRenderProcessGone：渲染进程一崩（或被系统 OOM
    // 回收），Chromium 会走 crashpad 直接 abort 宿主进程，整个 App 秒退。这里接手：销毁已经死掉的
    // WebView，让宿主 Activity 重建一个新的 RustWebView；并对「一崩就重建、重建又崩」做节流，
    // 防止把闪退变成无限重建。
    companion object {
        private const val HGUOX_TAG = "HGuoXWebView"
        // 两次重建之间至少隔这么久（上游是 5s；重建成本是一次 Activity 全量重建，这里放宽到 30s）。
        private const val HGUOX_RECOVERY_COOLDOWN_MS = 30_000L
        // 滑动窗口：10 分钟内最多重建这么多次，超过就认定是崩溃循环，交回系统处理。
        private const val HGUOX_RECOVERY_WINDOW_MS = 10 * 60_000L
        private const val HGUOX_RECOVERY_MAX_IN_WINDOW = 3
        private val hguoxRecoveryLock = Any()
        private var hguoxLastRecoveryAtMs = 0L
        private var hguoxWindowStartMs = 0L
        private var hguoxRecoveryCount = 0
    }

    private fun hguoxFindWryActivity(ctx: Context?): WryActivity? {
        var cur = ctx
        var depth = 0
        while (cur != null && depth < 16) {
            if (cur is WryActivity) return cur
            cur = (cur as? android.content.ContextWrapper)?.baseContext
            depth += 1
        }
        return null
    }

    @android.annotation.TargetApi(android.os.Build.VERSION_CODES.O)
    override fun onRenderProcessGone(view: WebView, detail: RenderProcessGoneDetail): Boolean {
        val didCrash = try { detail.didCrash() } catch (_: Throwable) { true }
        val priority = try { detail.rendererPriorityAtExit() } catch (_: Throwable) { -1 }
        android.util.Log.e(
            HGUOX_TAG,
            "WebView 渲染进程消失（didCrash=" + didCrash + ", priority=" + priority + "），准备重建宿主 Activity"
        )

        val activity = hguoxFindWryActivity(view.context) ?: hguoxFindWryActivity(hguoxHostContextRef.get())
        if (activity == null || activity.isFinishing || activity.isDestroyed) {
            return false
        }
        if (activity.hguoxRecreatingForRenderLoss) {
            return true
        }

        val now = android.os.SystemClock.elapsedRealtime()
        val allowed = synchronized(hguoxRecoveryLock) {
            if (hguoxWindowStartMs == 0L || now - hguoxWindowStartMs > HGUOX_RECOVERY_WINDOW_MS) {
                hguoxWindowStartMs = now
                hguoxRecoveryCount = 0
            }
            val cooledDown =
                hguoxLastRecoveryAtMs == 0L || now - hguoxLastRecoveryAtMs >= HGUOX_RECOVERY_COOLDOWN_MS
            if (cooledDown && hguoxRecoveryCount < HGUOX_RECOVERY_MAX_IN_WINDOW) {
                hguoxLastRecoveryAtMs = now
                hguoxRecoveryCount += 1
                true
            } else {
                false
            }
        }
        if (!allowed) {
            android.util.Log.e(
                HGUOX_TAG,
                "30 秒内已重建过，或 10 分钟内已重建 " + HGUOX_RECOVERY_MAX_IN_WINDOW + " 次：判定崩溃循环，交回系统"
            )
            return false
        }

        // 先把死掉的 WebView 从视图树摘掉再 destroy，避免先 destroy 触发一轮 onPause/onResume。
        try {
            (view.parent as? android.view.ViewGroup)?.removeView(view)
        } catch (_: Throwable) {
        }
        try {
            view.destroy()
        } catch (_: Throwable) {
        }

        activity.hguoxRecreatingForRenderLoss = true
        Handler(Looper.getMainLooper()).post {
            if (activity.isFinishing || activity.isDestroyed) {
                activity.hguoxRecreatingForRenderLoss = false
                return@post
            }
            try {
                activity.recreate()
            } catch (ex: Throwable) {
                activity.hguoxRecreatingForRenderLoss = false
                android.util.Log.e(HGUOX_TAG, "recreate() 失败，交回系统处理", ex)
            }
        }
        return true
    }
