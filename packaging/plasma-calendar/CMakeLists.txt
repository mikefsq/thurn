# Thurn's events in Plasma's clock popup. Needs Plasma 6 and a running Thurn.
#   cmake -S packaging/plasma-calendar -B target/plasma-calendar -DCMAKE_INSTALL_PREFIX=/usr -DCMAKE_BUILD_TYPE=Release
#   cmake --build target/plasma-calendar
#   sudo cmake --install target/plasma-calendar
# Restart plasmashell, then enable Thurn in the clock's calendar settings.
cmake_minimum_required(VERSION 3.22)
project(thurn-plasma-calendar LANGUAGES CXX)

find_package(ECM 6.0 REQUIRED NO_MODULE)
set(CMAKE_MODULE_PATH ${ECM_MODULE_PATH})
include(KDEInstallDirs)
include(KDECMakeSettings)
include(KDECompilerSettings NO_POLICY_SCOPE)
include(ECMQmlModule)

find_package(Qt6 6.6 REQUIRED COMPONENTS Core DBus Qml)
# KDeclarative provides KF6::CalendarEvents, the clock's plugin interface.
find_package(KF6Declarative 6.0 REQUIRED)
find_package(KF6Config 6.0 REQUIRED)

add_library(thurnevents MODULE thurnevents.cpp thurnevents.h settings.h)
target_link_libraries(thurnevents PRIVATE Qt6::Core Qt6::DBus KF6::CalendarEvents KF6::ConfigCore)
install(TARGETS thurnevents DESTINATION ${KDE_INSTALL_PLUGINDIR}/plasmacalendarplugins)

# The settings page, and the QML type behind it.
ecm_add_qml_module(thurncalendarconfig URI dev.thurn.plasmacalendar GENERATE_PLUGIN_SOURCE)
target_sources(thurncalendarconfig PRIVATE config/clockcalendars.cpp config/clockcalendars.h settings.h)
target_include_directories(thurncalendarconfig PRIVATE config)
target_link_libraries(thurncalendarconfig PRIVATE Qt6::Core Qt6::DBus Qt6::Qml KF6::ConfigCore)
ecm_finalize_qml_module(thurncalendarconfig)
install(FILES config/ThurnConfig.qml DESTINATION ${KDE_INSTALL_PLUGINDIR}/plasmacalendarplugins/thurn)
