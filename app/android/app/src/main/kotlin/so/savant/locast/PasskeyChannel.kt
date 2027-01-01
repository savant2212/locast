package so.savant.locast

import android.app.Activity
import android.os.Build
import android.util.Log
import androidx.credentials.CredentialManager
import androidx.credentials.CreatePublicKeyCredentialRequest
import androidx.credentials.CreatePublicKeyCredentialResponse
import androidx.credentials.GetCredentialRequest
import androidx.credentials.GetPublicKeyCredentialOption
import androidx.credentials.PublicKeyCredential
import androidx.credentials.exceptions.CreateCredentialException
import androidx.credentials.exceptions.GetCredentialException
import com.google.android.gms.common.ConnectionResult
import com.google.android.gms.common.GoogleApiAvailability
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.launch
import org.json.JSONArray
import org.json.JSONObject

/**
 * Kotlin side of the passkey provider interface (android-app design D3):
 * the only module allowed to touch Google Play services. The GMS
 * Credential Manager backport is adapter #1; from Android 14 the platform
 * Credential Manager takes over. A device without a working provider gets
 * the spec'd "authentication unavailable" state via [isAvailable], never
 * a crash.
 *
 * Ceremonies return the WebAuthn payload JSON the server's webauthn-rs
 * verify step already consumes (ts/auth.ts / ts/enroll.ts wire format):
 * creation via `attestationResponseJson`, assertion via
 * `authenticationResponseJson`.
 */
class PasskeyChannel(
    private val activity: Activity,
    private val scope: CoroutineScope,
) : MethodChannel.MethodCallHandler {

    private val credentialManager by lazy { CredentialManager.create(activity) }

    override fun onMethodCall(call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            "isAvailable" -> result.success(isAvailable())
            "create" -> runCeremony(call, result) { requestJson ->
                val response = credentialManager.createCredential(
                    activity,
                    CreatePublicKeyCredentialRequest(requestJson),
                )
                if (response !is CreatePublicKeyCredentialResponse) {
                    error("unexpected create response: ${response::class.java.name}")
                }
                response.registrationResponseJson
            }
            "get" -> runCeremony(call, result) { requestJson ->
                val response = credentialManager.getCredential(
                    activity,
                    GetCredentialRequest(listOf(GetPublicKeyCredentialOption(requestJson))),
                )
                val credential = response.credential
                if (credential !is PublicKeyCredential) {
                    error("unexpected credential type: ${credential::class.java.name}")
                }
                credential.authenticationResponseJson
            }
            else -> result.notImplemented()
        }
    }

    /**
     * Below Android 14 passkeys ride the Google Play services backport,
     * so GMS presence decides availability; from 34 the platform
     * Credential Manager works without GMS.
     */
    private fun isAvailable(): Boolean {
        if (Build.VERSION.SDK_INT >= 34) return true
        return GoogleApiAvailability.getInstance()
            .isGooglePlayServicesAvailable(activity) == ConnectionResult.SUCCESS
    }

    private inline fun runCeremony(
        call: MethodCall,
        result: MethodChannel.Result,
        crossinline ceremony: suspend (String) -> String?,
    ) {
        val requestJson = call.argument<String>("requestJson")
        if (requestJson == null) {
            result.error("bad-request", "requestJson is required", null)
            return
        }
        scope.launch {
            try {
                val json = ceremony(requestJson)
                if (json == null) {
                    result.error("ceremony-failed", "the provider returned no credential", null)
                } else {
                    result.success(jsonToMap(JSONObject(json)))
                }
            } catch (err: GetCredentialException) {
                result.error(failureKind(err), err.message, null)
            } catch (err: CreateCredentialException) {
                result.error(failureKind(err), err.message, null)
            } catch (err: Exception) {
                Log.w(TAG, "passkey ceremony failed", err)
                result.error("ceremony-failed", err.message, null)
            }
        }
    }

    private fun failureKind(err: Exception): String {
        val name = err::class.java.simpleName.lowercase()
        return when {
            name.contains("cancel") -> "cancelled"
            name.contains("nocredential") ||
                name.contains("providermissing") ||
                name.contains("providerconfiguration") -> "unavailable"
            else -> "ceremony-failed"
        }
    }

    private fun jsonToMap(json: JSONObject): Map<String, Any?> {
        val map = mutableMapOf<String, Any?>()
        for (key in json.keys()) {
            map[key] = when (val value = json.get(key)) {
                is JSONObject -> jsonToMap(value)
                is JSONArray -> (0 until value.length()).map { i ->
                    val element = value.get(i)
                    if (element is JSONObject) jsonToMap(element) else element
                }
                else -> value
            }
        }
        return map
    }

    companion object {
        const val CHANNEL = "so.savant.locast/passkeys"
        private const val TAG = "PasskeyChannel"
    }
}