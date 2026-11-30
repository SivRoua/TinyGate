idf_component_register(
    SRCS "src/tg_power.c"
    INCLUDE_DIRS "include"
    REQUIRES esp_common esp_driver_gpio esp_adc esp_hw_support freertos log
    PRIV_REQUIRES esp_hal_gpio
)

set(TG_POWER_DIVIDER_RATIO "$ENV{TG_POWER_DIVIDER_RATIO}" CACHE STRING
    "Verified VCAP to GPIO6 voltage ratio. Empty disables voltage sampling.")
if(NOT TG_POWER_DIVIDER_RATIO STREQUAL "")
    if(NOT TG_POWER_DIVIDER_RATIO MATCHES "^[0-9]+([.][0-9]+)?$"
       OR TG_POWER_DIVIDER_RATIO LESS 1.666667)
        message(FATAL_ERROR "TG_POWER_DIVIDER_RATIO must scale 5.5 V below the GPIO6 ADC range")
    endif()
    target_compile_definitions(${COMPONENT_LIB} PRIVATE
        TG_POWER_DIVIDER_RATIO=${TG_POWER_DIVIDER_RATIO})
endif()
