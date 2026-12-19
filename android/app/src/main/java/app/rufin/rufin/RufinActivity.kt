package app.rufin.rufin

import app.rufin.rufin.platform.AndroidPermissions
import app.rufin.rufin.settings.AppTheme
import app.rufin.rufin.app.LibraryScreen
import app.rufin.rufin.settings.PreferencesConnection
import app.rufin.rufin.app.RufinConnection

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.viewModels
import androidx.activity.result.IntentSenderRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Modifier
import androidx.media3.common.util.UnstableApi
import app.rufin.rufin.diagnostics.FrameDiagnostics

@androidx.annotation.OptIn(UnstableApi::class)
@OptIn(ExperimentalMaterial3Api::class)
class RufinActivity : ComponentActivity() {
    private val connection: RufinConnection by viewModels()
    private val documentConsent = registerForActivityResult(ActivityResultContracts.StartIntentSenderForResult()) {
        AndroidPermissions.complete(it.resultCode == RESULT_OK)
    }
    private val documentPermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) {
        AndroidPermissions.complete(it)
    }
    private val openDocuments = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        if (result.resultCode == RESULT_OK) {
            val intent = result.data ?: return@registerForActivityResult
            val uris = intent.clipData?.let { clip -> (0 until clip.itemCount).map { clip.getItemAt(it).uri } }
                ?: listOfNotNull(intent.data)
            connection.openDocuments(uris, intent.flags)
        }
    }
    private val openFolder = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        if (result.resultCode == RESULT_OK) {
            val intent = result.data ?: return@registerForActivityResult
            val uri = intent.data ?: return@registerForActivityResult
            connection.addFolder(uri, intent.flags)
        }
    }
    private val saveDiagnosticLog = registerForActivityResult(ActivityResultContracts.CreateDocument("text/plain")) { uri ->
        if (uri != null) connection.saveDiagnosticLog(uri)
    }

    /** A room's invite link opened the app: the Rooms sheet offers to join it. */
    private fun offerRoom(intent: Intent?) {
        val link = intent?.takeIf { it.action == Intent.ACTION_VIEW }?.data
            ?.takeIf { it.scheme == "rufin" || (it.scheme == "https" && it.host == "rufin.app") } ?: return
        connection.room.offer(link.toString())
    }

    /** Hands pCloud's fragment-only implicit OAuth callback to the in-memory source setup session. */
    private fun offerPcloudOAuth(intent: Intent?) {
        if (intent?.action == Intent.ACTION_VIEW) connection.handlePcloudCallback(intent.data)
    }

    /** A spoken "play … on Rufin" opened the app. */
    private fun playFromSearch(intent: Intent?) {
        if (intent?.action != android.provider.MediaStore.INTENT_ACTION_MEDIA_PLAY_FROM_SEARCH) return
        val query = intent.getStringExtra(android.app.SearchManager.QUERY).orEmpty()
        connection.runAction { connection.connectedService().playFromSearch(query) }
    }

    /** A tap on the home screen opened the app at a place: a widget's cover, a launcher shortcut, a hold on a Quick
     *  Settings tile, which opens where the tile's setting is. */
    private fun openPlace(intent: Intent?) {
        val address = intent?.takeIf { it.action == app.rufin.rufin.home.HomeIntents.OPEN }?.data
        if (address != null) {
            app.rufin.rufin.home.HomeShortcuts.used(this, intent)
            connection.place = app.rufin.rufin.home.HomeIntents.place(address)
        }
        else if (intent?.action == android.service.quicksettings.TileService.ACTION_QS_TILE_PREFERENCES) {
            @Suppress("DEPRECATION")
            val tile = intent.getParcelableExtra<android.content.ComponentName>(Intent.EXTRA_COMPONENT_NAME)?.className
            connection.place = app.rufin.rufin.home.HomePlace(
                if (tile == app.rufin.rufin.home.SleepTimerTile::class.java.name) app.rufin.rufin.home.HomeIntents.SLEEP_TIMER_SHEET
                else app.rufin.rufin.home.HomeIntents.PLAYER, null, "")
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        offerRoom(intent)
        offerPcloudOAuth(intent)
        playFromSearch(intent)
        openPlace(intent)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) { offerRoom(intent); offerPcloudOAuth(intent); playFromSearch(intent); openPlace(intent) }
        val model = connection
        val content = androidx.compose.ui.platform.ComposeView(this)
        setContentView(KeyRoot(this).apply { key = ::shortcutKey; addView(content) })
        content.setContent {
            val measureFrames = BuildConfig.DEBUG || model.debugLogging
            DisposableEffect(measureFrames) {
                val diagnostics = if (measureFrames)
                    FrameDiagnostics(window, (1_000_000_000.0 / androidx.core.content.ContextCompat.getDisplayOrDefault(this@RufinActivity).refreshRate).toLong()) else null
                onDispose { diagnostics?.close() }
            }
            val preferences = remember { PreferencesConnection(connection, this@RufinActivity) }
            LaunchedEffect(preferences) {
                try { preferences.observe() }
                catch (cancelled: kotlinx.coroutines.CancellationException) { throw cancelled }
                catch (error: Exception) { connection.runAction { throw error } }
            }
            AppTheme(preferences) {
                LibraryScreen(connection, preferences,
                    onOpen = {
                        openDocuments.launch(Intent(Intent.ACTION_OPEN_DOCUMENT)
                            .setType("*/*")
                            .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION))
                    },
                    onAddFolder = {
                        openFolder.launch(Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
                            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
                                Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION or Intent.FLAG_GRANT_PREFIX_URI_PERMISSION))
                    },
                    onSaveLog = { saveDiagnosticLog.launch("rufin-debug.log") },
                )
            }
        }
    }

    override fun onDestroy() {
        if (!isChangingConfigurations) AndroidPermissions.cancel()
        super.onDestroy()
    }

    override fun onStart() {
        super.onStart()
        connection.connect.foreground()
        AndroidPermissions.attach { prompt ->
            when (prompt) {
                is AndroidPermissions.Prompt.Consent -> documentConsent.launch(IntentSenderRequest.Builder(prompt.sender).build())
                is AndroidPermissions.Prompt.Permission -> documentPermission.launch(prompt.permission)
            }
        }
    }

    override fun onStop() {
        AndroidPermissions.detach()
        super.onStop()
    }

    /**
     * Leaving the app while a video plays keeps its picture in a window over the next app.
     * Android 12 and later do that by themselves, from the window the player described.
     */
    override fun onUserLeaveHint() {
        super.onUserLeaveHint()
        if (android.os.Build.VERSION.SDK_INT < android.os.Build.VERSION_CODES.O ||
            android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.S ||
            !app.rufin.rufin.player.PictureInPicture.playing ||
            !packageManager.hasSystemFeature(android.content.pm.PackageManager.FEATURE_PICTURE_IN_PICTURE)) return
        enterPictureInPictureMode(android.app.PictureInPictureParams.Builder().build())
    }

    /** A hardware key runs its shortcut before the page sees it; one without a modifier is a field's while it is
     *  typed into. Volume and media keys stay the system's. */
    private fun shortcutKey(event: android.view.KeyEvent): Boolean {
        if (event.action != android.view.KeyEvent.ACTION_DOWN || app.rufin.rufin.app.KeyPress.systemKey(event)) return false
        if (connection.keyCapture?.invoke(event) == true) return true
        val typing = currentFocus?.onCheckIsTextEditor() == true
        return connection.keys?.press(event, typing) == true
    }

    override fun onProvideKeyboardShortcuts(data: MutableList<android.view.KeyboardShortcutGroup>, menu: android.view.Menu?, deviceId: Int) {
        super.onProvideKeyboardShortcuts(data, menu, deviceId)
        connection.keys?.groups()?.let(data::addAll)
    }

    override fun onPictureInPictureModeChanged(isInPictureInPictureMode: Boolean, newConfig: android.content.res.Configuration) {
        super.onPictureInPictureModeChanged(isInPictureInPictureMode, newConfig)
        app.rufin.rufin.player.PictureInPicture.shown = isInPictureInPictureMode
    }

}

/** Takes the shell's keys before the input method does. Android leaves touch mode for a key that types (Space) before
 *  the window's views see it and hands the focus to the first control, which then shows its ring. A key reaches this
 *  view only through the focus, so it holds the focus whenever nothing inside it does; focused itself, it also keeps
 *  the focus when Android leaves touch mode. */
private class KeyRoot(context: android.content.Context) : android.widget.FrameLayout(context) {
    var key: (android.view.KeyEvent) -> Boolean = { false }

    init {
        isFocusableInTouchMode = true
        // A screen reader passes it by: it holds the focus, never anything to read.
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.O) defaultFocusHighlightEnabled = false
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        if (!hasFocus()) requestFocus()
    }

    override fun dispatchKeyEventPreIme(event: android.view.KeyEvent) = key(event) || super.dispatchKeyEventPreIme(event)

    /** A stop only as the start: Tab leads from it into the page, never back to it. */
    override fun addFocusables(views: java.util.ArrayList<android.view.View>, direction: Int, focusableMode: Int) {
        if (isFocused) super.addFocusables(views, direction, focusableMode)
        else for (index in 0 until childCount) getChildAt(index).addFocusables(views, direction, focusableMode)
    }
}
