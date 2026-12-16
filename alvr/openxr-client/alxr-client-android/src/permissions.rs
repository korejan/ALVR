#![cfg(target_os = "android")]
use jni::objects::{JObject, JObjectArray, JString};
use jni::{jni_sig, jni_str};
use std::collections::HashSet;

// Android SDK compile-time constants (PackageManager / PermissionInfo).
const GET_PERMISSIONS: i32 = 0x1000;
const PERMISSION_GRANTED: i32 = 0;
const PROTECTION_DANGEROUS: i32 = 1;

const REQUESTED_PERMISSIONS: &[&str] = &[
    "android.permission.RECORD_AUDIO",
    "android.permission.READ_EXTERNAL_STORAGE",
    "android.permission.EYE_TRACKING",
    "android.permission.EYE_TRACKING_FINE",
    "android.permission.FACE_TRACKING",
    "android.permission.HAND_TRACKING",
    // "android.permission.SCENE_UNDERSTANDING",
    "horizonos.permission.EYE_TRACKING",
    "horizonos.permission.FACE_TRACKING",
    "com.oculus.permission.EYE_TRACKING",
    "com.oculus.permission.FACE_TRACKING",
    "com.magicleap.permission.EYE_TRACKING",
    "com.picovr.permission.HAND_TRACKING",
    "com.picovr.permission.EYE_TRACKING",
    // Re-enable when Pico runtime supports it.
    // "com.picovr.permission.FACE_TRACKING",
];

fn declared_permissions(
    activity: &JObject,
    package_manager: &JObject,
    env: &mut jni::Env,
) -> jni::errors::Result<HashSet<String>> {
    let package_name = env
        .call_method(
            activity,
            jni_str!("getPackageName"),
            jni_sig!("()Ljava/lang/String;"),
            &[],
        )?
        .l()?;

    let package_info = env
        .call_method(
            package_manager,
            jni_str!("getPackageInfo"),
            jni_sig!("(Ljava/lang/String;I)Landroid/content/pm/PackageInfo;"),
            &[(&package_name).into(), GET_PERMISSIONS.into()],
        )?
        .l()?;

    let requested = env
        .get_field(
            &package_info,
            jni_str!("requestedPermissions"),
            jni_sig!("[Ljava/lang/String;"),
        )?
        .l()?;
    if requested.is_null() {
        return Ok(HashSet::new());
    }

    let requested = env.cast_local::<JObjectArray<JString>>(requested)?;
    let len = requested.len(env)?;
    let mut declared = HashSet::with_capacity(len);
    for idx in 0..len {
        let elem = requested.get_element(env, idx)?;
        if !elem.is_null() {
            declared.insert(elem.try_to_string(env)?);
        }
    }
    Ok(declared)
}

fn is_runtime_permission(
    package_manager: &JObject,
    permission: &JString,
    env: &mut jni::Env,
) -> jni::errors::Result<bool> {
    let perm_info = match env.call_method(
        package_manager,
        jni_str!("getPermissionInfo"),
        jni_sig!("(Ljava/lang/String;I)Landroid/content/pm/PermissionInfo;"),
        &[permission.into(), 0.into()],
    ) {
        Ok(val) => val.l()?,
        Err(jni::errors::Error::JavaException) => {
            if let Some(exc) = env.exception_occurred() {
                env.exception_clear();
                if env.is_instance_of(
                    &exc,
                    jni_str!("android/content/pm/PackageManager$NameNotFoundException"),
                )? {
                    return Ok(false);
                }
                env.throw(exc)?;
            }
            return Err(jni::errors::Error::JavaException);
        }
        Err(err) => return Err(err),
    };

    if perm_info.is_null() {
        return Ok(false);
    }

    let protection = env
        .call_method(&perm_info, jni_str!("getProtection"), jni_sig!("()I"), &[])?
        .i()?;
    Ok(protection == PROTECTION_DANGEROUS)
}

fn request_permissions(
    activity: &JObject,
    permissions: &[JString],
    env: &mut jni::Env,
) -> jni::errors::Result<()> {
    if permissions.is_empty() {
        return Ok(());
    }

    let perm_array = JObjectArray::<JString>::new(env, permissions.len(), JString::null())?;
    for (idx, permission) in permissions.iter().enumerate() {
        perm_array.set_element(env, idx, permission)?;
    }

    env.call_method(
        activity,
        jni_str!("requestPermissions"),
        jni_sig!("([Ljava/lang/String;I)V"),
        &[(&perm_array).into(), 0.into()],
    )?;
    Ok(())
}

pub fn check_android_permissions(
    activity: jni::sys::jobject,
    env: &mut jni::Env,
) -> jni::errors::Result<()> {
    let activity = unsafe { JObject::from_raw(&*env, activity) };
    let package_manager = env
        .call_method(
            &activity,
            jni_str!("getPackageManager"),
            jni_sig!("()Landroid/content/pm/PackageManager;"),
            &[],
        )?
        .l()?;

    let declared = declared_permissions(&activity, &package_manager, env)?;
    let mut to_request = Vec::new();

    for &perm_name in REQUESTED_PERMISSIONS {
        if !declared.contains(perm_name) {
            continue;
        }

        let jperm = env.new_string(perm_name)?;
        let status = env
            .call_method(
                &activity,
                jni_str!("checkSelfPermission"),
                jni_sig!("(Ljava/lang/String;)I"),
                &[(&jperm).into()],
            )?
            .i()?;
        if status != PERMISSION_GRANTED && is_runtime_permission(&package_manager, &jperm, env)? {
            to_request.push(jperm);
        }
    }

    request_permissions(&activity, &to_request, env)
}
