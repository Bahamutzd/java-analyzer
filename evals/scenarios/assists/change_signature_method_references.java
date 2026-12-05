//- /app/ObjectUtils.java before
package app;

import java.util.function.BiFunction;

public class ObjectUtils {
    public static <T> T getIfNull(T object, T defaultValue) {
        return object != null ? object : defaultValue;
    }

    public static <T> T getOrDefault(T object, T defaultValue) {
        return object != null ? object : defaultValue;
    }

    static void assertNotNull(BiFunction<Object, Object, Object> getter) {
        getter.apply(null, null);
    }

    static void run() {
        assertNotNull(ObjectUtils::getOrDefault);
        assertNotNull(ObjectUtils::getIfNull);
    }
}
//- /app/ObjectUtils.java
package app;

import java.util.function.BiFunction;

public class ObjectUtils {
    public static <T> T getIfNull(T object, T defaultValue) {
        return object != null ? object : defaultValue;
    }

    public static <T> T getOrDefault(T object, T defaultValue) {
        return object != null ? object : defaultValue;
    }

    static void /*@decl*/assertNotNull(BiFunction<Object, Object, Object> getter, String description) {
        getter.apply(null, null);
    }

    static void run() {
        assertNotNull(ObjectUtils::getOrDefault);
        assertNotNull(ObjectUtils::getIfNull);
    }
}
//? assist change_signature decl ; has "assertNotNull(ObjectUtils::getOrDefault, null);" ; has "assertNotNull(ObjectUtils::getIfNull, null);" ; has "static <T> T getIfNull"
