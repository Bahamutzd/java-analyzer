//- /app/src/main/java/app/BasicAuthenticationConfig.java
package app;

import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;

@ConditionalOnProperty(name = "/*@name*/petclinic.security.enable", havingValue = "/*@having*/true")
class BasicAuthenticationConfig {}

//- /app/src/main/java/app/DisableSecurityConfig.java
package app;

import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;

@ConditionalOnProperty(value = "/*@value*/petclinic.security.enable", havingValue = "false")
class DisableSecurityConfig {}

//- /app/src/main/java/app/Features.java
package app;

import org.springframework.beans.factory.annotation.Value;
import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;
import org.springframework.core.env.Environment;

class Features {
    @ConditionalOnProperty(prefix = "/*@prefix*/app", name = {"/*@enabled*/enabled", "/*@mode*/mode"}, havingValue = "on")
    static class Both {}

    @ConditionalOnProperty(prefix = "app.", name = "/*@dotted*/mode")
    static class Dotted {}

    @ConditionalOnProperty("/*@positional*/feature.flag")
    static class Positional {}

    @ConditionalOnProperty(value = {"/*@relaxed*/app.feature-name"})
    static class Relaxed {}

    @ConditionalOnProperty(name = "/*@absent*/app.absent", matchIfMissing = true)
    static class Absent {}

    @ConditionalOnProperty(name = "/*@both*/app.mode", value = "feature.flag")
    static class Both2 {}

    @ConditionalOnProperty(prefix = " ", name = "/*@emspace*/mode")
    static class EmSpace {}

    @ConditionalOnProperty(name = "/*@parent*/app")
    static class Parent {}

    @Value("${/*@val*/petclinic.security.enable}")
    boolean secured;

    String plain = "/*@plain*/petclinic.security.enable";

    String lookup(Environment env) {
        return env.getProperty("/*@env*/petclinic.security.enable");
    }
}

//- /app/src/main/java/app/lookalike/Toggle.java
package app.lookalike;

@ConditionalOnProperty(name = "/*@lookalike*/petclinic.security.enable")
class Toggle {}

@interface ConditionalOnProperty {
    String[] name() default {};
}

//- /app/src/main/java/org/springframework/beans/factory/annotation/Value.java
package org.springframework.beans.factory.annotation;

public @interface Value {
    String value();
}

//- /app/src/main/java/org/springframework/core/env/Environment.java
package org.springframework.core.env;

public interface Environment {
    String getProperty(String key);
}

//- /app/src/main/java/org/springframework/boot/autoconfigure/condition/ConditionalOnProperty.java
package org.springframework.boot.autoconfigure.condition;

public @interface ConditionalOnProperty {
    String[] value() default {};
    String prefix() default "";
    String[] name() default {};
    String havingValue() default "";
    boolean matchIfMissing() default false;
}

//- /app/src/main/resources/application.properties
/*@secdef*/petclinic.security.enable=true
/*@flagdef*/feature.flag=on

//- /app/src/main/resources/application.yml
/*@appdef*/app:
  /*@enableddef*/enabled: on
  /*@modedef*/mode: fast
  /*@featuredef*/featureName: x
" .mode": wrong

//? def name -> secdef
//? def value -> secdef
//? def enabled -> enableddef
//? def mode -> modedef
//? def dotted -> modedef
//? def positional -> flagdef
//? def relaxed -> featuredef
//? def having -> none
//? def prefix -> none
//? def absent -> none
//? def both -> none
//? def emspace -> none
//? def parent -> none
//? def lookalike -> none
//? def val -> secdef
//? def env -> secdef
//? hover mode ~ "app.mode = fast"
//? refs secdef = name value val env
//? refs modedef = mode dotted
//? refs featuredef = relaxed
//? refs appdef =
//? diag none
//? diag only unresolved-config-property
