package org.hitode.launcher

import android.graphics.Rect
import android.view.ActionMode
import android.view.Menu
import android.view.MenuItem
import android.view.View
import org.json.JSONArray

/** WebView may start selection before the page delivers its selectionchange. */
internal class SubtitleMenu(private val dispatch: (String) -> Unit) {
    private var active: ActionMode? = null
    private var items = JSONArray()

    fun update(json: String) {
        items = JSONArray(json)
        active?.invalidate()
    }

    fun wrap(original: ActionMode.Callback) = object : ActionMode.Callback2() {
        private var populated = false

        override fun onCreateActionMode(mode: ActionMode, menu: Menu): Boolean {
            if (!original.onCreateActionMode(mode, menu)) return false
            active = mode
            return true
        }

        override fun onPrepareActionMode(mode: ActionMode, menu: Menu): Boolean {
            val changed = original.onPrepareActionMode(mode, menu)
            if (!populated && items.length() == 0) return changed
            menu.removeGroup(GROUP)
            for (i in 0 until items.length()) {
                val item = items.getJSONObject(i)
                menu.add(GROUP, Menu.NONE, Menu.NONE, item.getString("title")).setOnMenuItemClickListener {
                    dispatch(item.getString("action"))
                    true
                }
            }
            if (!populated) dispatch("shown")
            populated = items.length() > 0
            return true
        }

        override fun onGetContentRect(mode: ActionMode, view: View, outRect: Rect) {
            if (original is ActionMode.Callback2) original.onGetContentRect(mode, view, outRect)
            else super.onGetContentRect(mode, view, outRect)
        }

        override fun onActionItemClicked(mode: ActionMode, item: MenuItem) = original.onActionItemClicked(mode, item)

        override fun onDestroyActionMode(mode: ActionMode) {
            if (active === mode) active = null
            original.onDestroyActionMode(mode)
        }
    }

    private companion object {
        const val GROUP = 0x4844
    }
}
