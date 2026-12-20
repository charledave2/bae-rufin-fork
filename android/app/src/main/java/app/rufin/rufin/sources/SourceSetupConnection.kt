package app.rufin.rufin.sources

import androidx.compose.foundation.text.input.TextFieldState
import androidx.compose.foundation.text.input.clearText
import androidx.compose.runtime.*
import androidx.lifecycle.viewModelScope
import app.rufin.rufin.app.RufinConnection
import app.rufin.rufin.core.*
import app.rufin.rufin.shared.rufin_core.*
import app.rufin.rufin.shared.sources.*
import kotlinx.coroutines.*
import app.rufin.rufin.ui.userMessage
import android.net.Uri
import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import java.security.MessageDigest
import java.security.SecureRandom
import android.util.Base64

internal data class PcloudFolder(val name: String, val path: String, val folderId: Long)
internal data class PcloudFolderPath(val folderId: Long, val path: String)

@androidx.annotation.OptIn(androidx.media3.common.util.UnstableApi::class)
internal class SourceSetupConnection(private val model: RufinConnection, val sourceId: String?) {
    var form by mutableStateOf(SourceForm())
        private set
    private val scope = CoroutineScope(SupervisorJob(model.viewModelScope.coroutineContext[Job]) + Dispatchers.Main.immediate)
    private var bridge: SourceOwner? = null
    private var auth: SourceAuthorization? = null
    private var saved: SourceAuthorization? = null
    private var task: Job? = null
    private var plexLan = emptyList<DiscoveredServer>()
    private var discoverySubscription: SourceDiscoverySubscription? = null
    /** OAuth bearer credentials stay only in this short-lived setup-session memory. */
    private var pcloudAccessToken: String? = null
    private var pcloudOAuthState: String? = null
    private var pcloudHostname: String? = null
    private var pcloudUid: String? = null
    private var pcloudLocationId: String? = null
    var pcloudSignedIn by mutableStateOf(false)
        private set
    var pcloudOAuthPending by mutableStateOf(false)
        private set
    var pcloudFolderStack by mutableStateOf<List<PcloudFolderPath>>(emptyList())
        private set
    var pcloudFolders by mutableStateOf<List<PcloudFolder>>(emptyList())
        private set
    var closed = false
        private set
    var providers by mutableStateOf<List<Pair<String, String>>>(emptyList())
        private set
    var ready by mutableStateOf(false)
        private set
    var working by mutableStateOf(false)
        private set
    var failure by mutableStateOf<String?>(null)
        private set
    var discovery by mutableStateOf<DiscoveryUpdate?>(null)
        private set
    /** What the source list's search found; null until the first search ends. */
    var found by mutableStateOf<List<FoundServer>?>(null)
        private set
    var finding by mutableStateOf(false)
        private set
    var choices by mutableStateOf<List<SourceChoice>>(emptyList())
        private set
    var profiles by mutableStateOf<List<SourceChoice>>(emptyList())
        private set
    var savedAccounts by mutableStateOf<List<SourceChoice>>(emptyList())
        private set
    var selectedServer by mutableStateOf(0u)
    var selectedProfile by mutableStateOf(0u)
    val homePin = TextFieldState()
    var code by mutableStateOf<String?>(null)
        private set
    var browserUrl by mutableStateOf<String?>(null)
        private set
    var authorized by mutableStateOf(false)
        private set
    var choosingProfiles by mutableStateOf(false)
        private set

    init {
        scope.launch {
            try {
                val service = model.connectedService()
                val runtime = service.runtime.value?.getOrThrow() ?: return@launch
                val setup = runtime.source()
                bridge = setup
                providers = listOf("local" to "Local", "jellyfin" to "Jellyfin", "emby" to "Emby", "plex" to "Plex", "navidrome" to "Navidrome", "subsonic" to "OpenSubsonic", "webdav" to "WebDAV", "smb" to "SMB / Samba", "pcloud" to "pCloud").map { (kind, title) -> kind to translate(title) }
                sourceId?.let { form.load(withContext(Dispatchers.IO) { setup.editable(it) } ?: error(translate("Source is no longer available"))) }
                ready = true
                // Where the network needs no prompt, the list opens with what is on it.
                if (sourceId == null && service.hasLocalNetworkAccess()) find(model.sources?.sources?.isEmpty() == true)
                val subscription = setup.subscribeDiscovery()
                discoverySubscription = subscription
                launch {
                    try { while (isActive) {
                        val update = withContext(Dispatchers.Default) { subscription.next() }
                        discovery = update
                        if (update.provider == DiscoveryProvider.PLEX) plexLan = update.servers
                    } }
                    catch (cancelled: CancellationException) { throw cancelled }
                    catch (error: Exception) { failure = error.userMessage() }
                }
                if (form.kind == "plex" && sourceId == null) loadSavedAccounts()
            } catch (cancelled: CancellationException) { throw cancelled }
            catch (error: Exception) { failure = error.userMessage() }
        }
    }

    private fun run(block: suspend () -> Unit) {
        task?.cancel()
        task = scope.launch {
            working = true; failure = null
            try { block() }
            catch (cancelled: CancellationException) { throw cancelled }
            catch (error: Exception) { failure = error.userMessage() }
            finally { working = false }
        }
    }
    fun reportError(error: Exception) { failure = error.userMessage() }
    /** The edited source as core last published it; a remote folder's connection is not among them. */
    val source get() = model.sources?.sources?.find { it.id == sourceId }
    fun selectProvider(kind: String, server: FoundServer? = null) {
        cancelAuthorization()
        form = SourceForm().also {
            it.kind = kind
            if (server != null && kind != "plex") { it.name = server.name; it.url = server.address; it.manualEmby = true }
        }
        discovery = null
        if (kind == "plex") loadSavedAccounts()
    }
    /** Servers on this network and, on the first run, Rufin devices to join; Android asks for the network first. */
    fun find(devices: Boolean) {
        if (finding) return
        scope.launch {
            finding = true
            try {
                if (!model.connectedService().requestLocalNetworkAccess()) error(translate("Local network permission was denied"))
                if (devices) model.connect.action(app.rufin.rufin.shared.rufin_core.Action.Discover)
                found = bridge?.findServers().orEmpty()
            } catch (cancelled: CancellationException) { throw cancelled }
            catch (error: Exception) { failure = error.userMessage() }
            finally { finding = false }
        }
    }
    private fun replaceAuthorization(session: SourceAuthorization) {
        auth?.let { it.cancel(); it.destroy() }
        auth = session
        code = null; browserUrl = null; authorized = false; choosingProfiles = false
        choices = emptyList(); profiles = emptyList(); selectedServer = 0u; selectedProfile = 0u
    }
    fun cancelAuthorization() {
        task?.cancel()
        auth?.let { it.cancel(); it.destroy() }
        auth = null
        code = null; browserUrl = null; authorized = false; choosingProfiles = false
        choices = emptyList(); profiles = emptyList(); working = false
        pcloudOAuthState = null
        pcloudOAuthPending = false
        pcloudAccessToken = null
        pcloudHostname = null
        pcloudSignedIn = false
        pcloudUid = null; pcloudLocationId = null
        pcloudFolderStack = emptyList(); pcloudFolders = emptyList()
    }

    /** Starts pCloud's implicit OAuth flow; its one-time state is checked before accepting the fragment token. */
    fun pcloudLogin(openBrowser: (String) -> Unit) {
        val stateBytes = ByteArray(32).also(SecureRandom()::nextBytes)
        val state = Base64.encodeToString(stateBytes, Base64.URL_SAFE or Base64.NO_WRAP or Base64.NO_PADDING)
        pcloudOAuthState = state
        pcloudOAuthPending = true
        pcloudAccessToken = null
        pcloudSignedIn = false
        pcloudUid = null; pcloudLocationId = null
        pcloudFolderStack = emptyList(); pcloudFolders = emptyList()
        val redirect = Uri.Builder().scheme(PCLOUD_OAUTH_SCHEME).authority(PCLOUD_OAUTH_HOST).build().toString()
        val url = Uri.parse("https://my.pcloud.com/oauth2/authorize").buildUpon()
            .appendQueryParameter("client_id", "XkMKuQQEJCF")
            .appendQueryParameter("response_type", "token")
            .appendQueryParameter("redirect_uri", redirect)
            .appendQueryParameter("state", state)
            .build().toString()
        failure = null
        browserUrl = url
        try { openBrowser(url) } catch (error: Exception) {
            pcloudOAuthState = null; pcloudOAuthPending = false; browserUrl = null; reportError(error)
        }
    }

    /** Accepts only the registered app callback and a fragment carrying the exact outstanding state. */
    fun handlePcloudCallback(uri: Uri?) {
        val expectedState = pcloudOAuthState ?: return
        if (uri == null || uri.scheme?.equals(PCLOUD_OAUTH_SCHEME, ignoreCase = true) != true || uri.host != PCLOUD_OAUTH_HOST ||
            uri.port != -1 || !uri.path.isNullOrEmpty() || uri.query != null || uri.encodedFragment.isNullOrEmpty()) {
            pcloudOAuthState = null
            pcloudOAuthPending = false
            browserUrl = null
            failure = translate("pCloud sign-in could not be verified")
            return
        }
        val fragment = Uri.parse("https://oauth-callback.invalid/?${uri.encodedFragment}")
        val receivedState = fragment.getQueryParameter("state").orEmpty()
        if (!MessageDigest.isEqual(expectedState.toByteArray(Charsets.UTF_8), receivedState.toByteArray(Charsets.UTF_8))) {
            pcloudOAuthState = null
            pcloudOAuthPending = false
            browserUrl = null
            failure = translate("pCloud sign-in could not be verified")
            return
        }
        pcloudOAuthState = null
        pcloudOAuthPending = false
        browserUrl = null
        val token = fragment.getQueryParameter("access_token").orEmpty()
        val requestedHost = fragment.getQueryParameter("hostname").orEmpty().lowercase()
        val locationId = fragment.getQueryParameter("locationid").orEmpty()
        val hostname = requestedHost.takeIf { it in PCLOUD_API_HOSTS } ?: when (locationId) {
            "1" -> "api.pcloud.com"
            "2" -> "eapi.pcloud.com"
            else -> null
        }
        if (token.isBlank() || hostname == null) {
            failure = translate("pCloud sign-in response was incomplete")
            return
        }
        pcloudAccessToken = token
        pcloudSignedIn = true
        pcloudHostname = hostname
        pcloudUid = fragment.getQueryParameter("uid")?.takeIf(String::isNotBlank)
        pcloudLocationId = locationId.takeIf(String::isNotBlank)
        form.url = "pcloud://$hostname/"
        showPcloudFolders()
    }

    fun showPcloudFolders() = run {
        val token = pcloudAccessToken ?: error(translate("Sign in to pCloud first"))
        val host = pcloudHostname ?: error(translate("Sign in to pCloud first"))
        val root = PcloudFolderPath(0L, "/")
        val folders = withContext(Dispatchers.IO) { listPcloudFolders(host, token, root.folderId, root.path) }
        pcloudFolderStack = listOf(root)
        pcloudFolders = folders
    }

    fun openPcloudFolder(folder: PcloudFolder) = run {
        val token = pcloudAccessToken ?: error(translate("Sign in to pCloud first"))
        val host = pcloudHostname ?: error(translate("Sign in to pCloud first"))
        val folders = withContext(Dispatchers.IO) { listPcloudFolders(host, token, folder.folderId, folder.path) }
        pcloudFolderStack = pcloudFolderStack + PcloudFolderPath(folder.folderId, folder.path)
        pcloudFolders = folders
    }

    fun upPcloudFolder() = run {
        val stack = pcloudFolderStack
        if (stack.size > 1) {
            val parent = stack[stack.lastIndex - 1]
            val token = pcloudAccessToken ?: error(translate("Sign in to pCloud first"))
            val host = pcloudHostname ?: error(translate("Sign in to pCloud first"))
            val folders = withContext(Dispatchers.IO) { listPcloudFolders(host, token, parent.folderId, parent.path) }
            pcloudFolderStack = stack.dropLast(1)
            pcloudFolders = folders
        }
    }

    private fun listPcloudFolders(hostname: String, token: String, folderId: Long, parentPath: String): List<PcloudFolder> {
        require(hostname in PCLOUD_API_HOSTS) { translate("pCloud server is not allowed") }
        val connection = URL("https://$hostname/listfolder").openConnection() as HttpURLConnection
        try {
            connection.requestMethod = "POST"
            connection.connectTimeout = 15_000
            connection.readTimeout = 20_000
            connection.doOutput = true
            connection.setRequestProperty("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
            fun encode(value: String) = URLEncoder.encode(value, Charsets.UTF_8.name())
            val request = "folderid=$folderId&access_token=${encode(token)}"
            connection.outputStream.use { it.write(request.toByteArray(Charsets.UTF_8)) }
            if (connection.responseCode !in 200..299) error(translate("Could not load pCloud folders"))
            val response = connection.inputStream.bufferedReader(Charsets.UTF_8).use { it.readText() }
            val json = JSONObject(response)
            if (json.optInt("result", -1) != 0) error(translate("Could not load pCloud folders"))
            val contents = json.optJSONObject("metadata")?.optJSONArray("contents") ?: return emptyList()
            return (0 until contents.length()).mapNotNull { index ->
                val item = contents.optJSONObject(index) ?: return@mapNotNull null
                if (!item.optBoolean("isfolder")) return@mapNotNull null
                val name = item.optString("name").takeIf(String::isNotBlank) ?: return@mapNotNull null
                val id = item.optLong("folderid", -1L).takeIf { it >= 0L } ?: return@mapNotNull null
                val rawPath = item.optString("path").takeIf(String::isNotBlank)
                    ?: if (parentPath == "/") name else "${parentPath.trimEnd('/')}/$name"
                val path = rawPath.trim('/').takeIf(String::isNotBlank) ?: return@mapNotNull null
                PcloudFolder(name, path, id)
            }.sortedBy { it.name.lowercase() }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            if (error.message == translate("Could not load pCloud folders")) throw error
            throw IllegalStateException(translate("Could not load pCloud folders"))
        } finally {
            connection.disconnect()
        }
    }

    private companion object {
        val PCLOUD_API_HOSTS = setOf("api.pcloud.com", "eapi.pcloud.com")
        const val PCLOUD_OAUTH_SCHEME = "pclsdk-w-XkMKuQQEJCF"
        const val PCLOUD_OAUTH_HOST = "oauth2redirect"
    }
    private fun authorize(method: SourceAuthorizationMethod, openBrowser: (String) -> Unit) = run {
        val setup = bridge ?: return@run
        val session = withContext(Dispatchers.IO) { setup.authorize(method) }
        replaceAuthorization(session)
        while (true) when (val event = withContext(Dispatchers.Default) { session.next() }) {
            is SourceAuthorizationEvent.Code -> { code = event.code; browserUrl = event.url }
            is SourceAuthorizationEvent.OpenBrowser -> { browserUrl = event.url; openBrowser(event.url) }
            is SourceAuthorizationEvent.Ready -> {
                code = null
                if (event.kind == "plex") {
                    profiles = session.plexProfiles(null); choosingProfiles = true
                } else {
                    choices = withContext(Dispatchers.IO) { session.choices() }
                    session.fileSettings()?.let { form.loadFileSettings(it); form.secret.clearText() }
                    authorized = true
                }
                break
            }
        }
    }
    fun quickConnect(openBrowser: (String) -> Unit) = authorize(SourceAuthorizationMethod.Jellyfin(form.url, form.trustInvalidCertificate), openBrowser)
    fun embyLogin(pin: Boolean, openBrowser: (String) -> Unit) = authorize(SourceAuthorizationMethod.Emby(if (pin) EmbyConnectLoginMethod.Pin else EmbyConnectLoginMethod.Password(form.username, form.secret.text.toString())), openBrowser)
    fun plexLogin(browser: Boolean, openBrowser: (String) -> Unit) = authorize(SourceAuthorizationMethod.Plex(
        if (browser) PlexLoginMethod.Browser else PlexLoginMethod.Password(form.username, form.secret.text.toString(),
            form.verification.trim().takeIf(String::isNotEmpty))), openBrowser)
    fun nextcloud(openBrowser: (String) -> Unit) {
        val settings: FileSourceSettings
        val credentials: FileCredentials
        try { settings = form.fileSettings(); credentials = form.fileCredentials() }
        catch (error: Exception) { failure = error.userMessage(); return }
        authorize(SourceAuthorizationMethod.Nextcloud(settings, credentials), openBrowser)
    }
    private fun loadSavedAccounts() = run {
        saved?.destroy()
        saved = bridge?.savedPlexLogins()
        savedAccounts = saved?.choices().orEmpty()
    }
    fun useSaved(index: UInt) = run {
        val session = saved ?: return@run
        saved = null
        replaceAuthorization(session)
        profiles = session.plexProfiles(index); choosingProfiles = true
    }
    fun choosePlexProfile() = run {
        choices = auth?.plexServers(selectedProfile, homePin.text.toString().takeIf(String::isNotBlank), plexLan).orEmpty()
        choosingProfiles = false; authorized = true; selectedServer = 0u
    }
    fun changePlexProfile() { authorized = false; choosingProfiles = true; choices = emptyList() }
    suspend fun discover() {
        val provider = when (form.kind) { "jellyfin" -> DiscoveryProvider.JELLYFIN; "emby" -> DiscoveryProvider.EMBY; "plex" -> DiscoveryProvider.PLEX; else -> return }
        try {
            if (!model.connectedService().requestLocalNetworkAccess()) error(translate("Local network permission was denied"))
            bridge?.discoverServers(provider)
        } catch (cancelled: CancellationException) { throw cancelled }
        catch (error: Exception) { failure = error.userMessage() }
    }
    fun smbShares() = run {
        if (!model.connectedService().requestLocalNetworkAccess()) error(translate("Local network permission was denied"))
        choices = bridge?.smbShares(form.fileSettings(), form.fileCredentials()).orEmpty()
    }
    fun submit(onSuccess: () -> Unit) = run {
        if (form.kind in setOf("jellyfin", "emby", "navidrome", "subsonic") && form.localUrl.isNotBlank()
            && !model.connectedService().requestLocalNetworkAccess()) error(translate("Local network permission was denied"))
        if (form.kind == "pcloud") {
            val token = pcloudAccessToken.orEmpty()
            if (sourceId == null && token.isBlank()) error(translate("Sign in to pCloud first"))
            val host = pcloudHostname ?: Uri.parse(form.url).host?.takeIf { it in PCLOUD_API_HOSTS }
                ?: error(translate("Sign in to pCloud first"))
            val settings = form.pcloudFileSettings(host)
            (bridge ?: error(translate("Source setup is unavailable"))).savePcloud(sourceId, form.name.trim(), settings, token)
            pcloudAccessToken = null
            pcloudHostname = null
            pcloudSignedIn = false
            pcloudOAuthState = null
            pcloudOAuthPending = false
            pcloudUid = null; pcloudLocationId = null
            onSuccess()
            return@run
        }
        val session = auth
        if (authorized && session != null) {
            val input = when (form.kind) {
                "jellyfin" -> SourceAuthorizationInput.Jellyfin(form.optional(form.localUrl))
                "emby" -> SourceAuthorizationInput.Emby(selectedServer)
                "plex" -> SourceAuthorizationInput.Plex(selectedServer, form.url.trim().takeIf(String::isNotEmpty), form.trustInvalidCertificate)
                "webdav" -> SourceAuthorizationInput.Files(form.fileSettings(), form.fileCredentialsEdit())
                else -> error(translate("Select Source"))
            }
            session.finish(form.name, sourceId, form.integration, input)
        } else form.submit(bridge ?: error(translate("Source setup is unavailable")), sourceId)
        if (sourceId != null) {
            form.secret.clearText()
            auth?.destroy(); auth = null; authorized = false
        }
        onSuccess()
    }
    fun music(onSuccess: () -> Unit) = run {
        if (!model.addMediaLibraryForSetup()) error(translate("Music access permission was denied"))
        onSuccess()
    }
    fun folder(uri: android.net.Uri, onSuccess: () -> Unit) = run { model.addFolderForSetup(uri); onSuccess() }
    fun close() {
        if (closed) return
        closed = true
        scope.cancel()
        auth?.let { it.cancel(); it.destroy() }
        saved?.destroy()
        discoverySubscription?.destroy()
        bridge?.destroy()
        pcloudAccessToken = null; pcloudOAuthState = null; pcloudHostname = null
        pcloudSignedIn = false; pcloudOAuthPending = false
        pcloudUid = null; pcloudLocationId = null
    }
}
