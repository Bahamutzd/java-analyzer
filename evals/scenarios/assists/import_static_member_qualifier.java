//- /com/mysql/Schema.java
package com.mysql;
public class Schema { public static class Validation { public int level() { return 0; } } }
//- /jakarta/validation/Validation.java
package jakarta.validation;
public class Validation { public static Object buildDefaultValidatorFactory() { return null; } }
//- /app/Main.java
package app;

class Main {
    /*@type*/Validation kept;
    Object f() { return /*@call*/Validation.buildDefaultValidatorFactory(); }
}
//? assist add_import call ; has "import jakarta.validation.Validation;"
//? assist add_import#2 call ; has "import com.mysql.Schema.Validation;"
//? assist add_import type ; has "import com.mysql.Schema.Validation;"
