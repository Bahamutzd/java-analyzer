//? module app core lib:boot
//? module core lib:boot
//? module other lib:boot
//- /app/src/main/java/app/Secured.java module:app
package app;

import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;

@ConditionalOnProperty(name = "/*@app*/security.enable", havingValue = "true")
class Secured {}

//- /other/src/main/java/other/Open.java module:other
package other;

import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;

@ConditionalOnProperty(name = "/*@other*/security.enable", havingValue = "false")
class Open {}

//- /org/springframework/boot/autoconfigure/condition/ConditionalOnProperty.java lib:boot
package org.springframework.boot.autoconfigure.condition;

public @interface ConditionalOnProperty {
    String[] value() default {};
    String prefix() default "";
    String[] name() default {};
    String havingValue() default "";
}

//- /core/src/main/resources/application.properties module:core
/*@coredef*/security.enable=true

//- /other/src/main/resources/application.properties module:other
/*@otherdef*/security.enable=false

//? def app -> coredef
//? def other -> otherdef
//? refs coredef = app
//? refs otherdef = other
