// Le Mans Ultimate plugin: the game loads this DLL from its Plugins folder and calls it with telemetry and
// scoring updates. This file implements the game's plugin interface and converts its data into the structs in
// include/bono; the recorder in src/lib.rs (Rust, in the same DLL) writes them into the database.
//
// Ported from my-engineer's sim/lmu/lmu.cpp.
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX

#include <Windows.h>
#include <algorithm>
#include <atomic>
#include <chrono>
#include <climits>
#include <cmath>
#include <cstddef>
#include <cstring>
#include <filesystem>
#include <iterator>
#include <mutex>
#include <new>
#include <optional>
#include <shared_mutex>
#include <string>
#include <unordered_map>
#include <utility>
#include <vector>

#include "InternalsPlugin.hpp"
#include "SharedMemoryInterface.hpp"
#include "recorder.h"

// src/game_build.rs reads the game's build from the start of the LMU_Data mapping: a 32-bit integer after 16
// 32-bit events. A header that lays it out otherwise stops the build, rather than the plugin reading the wrong
// bytes.
static_assert(offsetof(SharedMemoryLayout, data) == 0 && offsetof(SharedMemoryObjectOut, generic) == 0);
static_assert(offsetof(SharedMemoryGeneric, gameVersion) == 16 * sizeof(uint32_t) &&
              sizeof(SharedMemoryGeneric::gameVersion) == sizeof(int32_t));

static double kelvin_to_celsius(double kelvin) {
    return kelvin - 273.15;
}

// LMU's car axes are +x left, +y up, +z back; bono_telemetry_s uses forward, right and up.
static void convert(const TelemInfoV01& in, bono_telemetry_s& out) {
    out.vehicle_id = in.mID;
    out.session_time = in.mElapsedTime;
    out.time_since_last_update = in.mDeltaTime;
    // The SDK only calls mLapNumber the "current lap number": seen in the game, it counts from 0 and
    // equals scoring's mTotalLaps (laps completed), so the lap the car is on is one more.
    out.lap = in.mLapNumber + 1;
    out.lap_start_time = in.mLapStartET;
    // The sign bit of mCurrentSector marks the pit lane.
    out.sector = in.mCurrentSector & 0x7FFFFFFF;
    out.in_pit_lane = in.mCurrentSector < 0;
    out.delta_best = in.mDeltaBest;
    out.gap_to_car_ahead = in.mTimeGapCarAhead;
    out.gap_to_car_behind = in.mTimeGapCarBehind;
    out.gap_to_place_ahead = in.mTimeGapPlaceAhead;
    out.gap_to_place_behind = in.mTimeGapPlaceBehind;
    out.state.track_limits_steps = in.mTrackLimitsSteps;

    out.position_x = in.mPos.x;
    out.position_y = in.mPos.y;
    out.position_z = in.mPos.z;
    // mOri rows convert car vectors to world x, y and z, so column 2 is the car's backward axis and
    // column 0 its left axis, in world coordinates.
    out.heading = std::atan2(in.mOri[0].z, in.mOri[2].z);
    out.pitch = std::atan2(-in.mOri[1].z, std::hypot(in.mOri[0].z, in.mOri[2].z));
    out.roll = std::atan2(in.mOri[1].x, std::hypot(in.mOri[0].x, in.mOri[2].x));
    out.speed = std::hypot(in.mLocalVel.x, in.mLocalVel.y, in.mLocalVel.z);
    // The car's velocity in world coordinates gives the direction of travel, in heading's convention.
    const double world_x = in.mOri[0].x * in.mLocalVel.x + in.mOri[0].y * in.mLocalVel.y + in.mOri[0].z * in.mLocalVel.z;
    const double world_z = in.mOri[2].x * in.mLocalVel.x + in.mOri[2].y * in.mLocalVel.y + in.mOri[2].z * in.mLocalVel.z;
    if (std::hypot(world_x, world_z) > 1.0) out.course = std::atan2(-world_x, -world_z);
    out.velocity_longitudinal = -in.mLocalVel.z;
    out.velocity_lateral = -in.mLocalVel.x;
    out.velocity_vertical = in.mLocalVel.y;
    out.acceleration_longitudinal = -in.mLocalAccel.z;
    out.acceleration_lateral = -in.mLocalAccel.x;
    out.acceleration_vertical = in.mLocalAccel.y;
    // LMU rotations already match: +x pitches up, +y yaws right, +z rolls right.
    out.pitch_rate = in.mLocalRot.x;
    out.yaw_rate = in.mLocalRot.y;
    out.roll_rate = in.mLocalRot.z;
    out.pitch_acceleration = in.mLocalRotAccel.x;
    out.yaw_acceleration = in.mLocalRotAccel.y;
    out.roll_acceleration = in.mLocalRotAccel.z;

    out.throttle = in.mUnfilteredThrottle;
    out.brake = in.mUnfilteredBrake;
    out.steering = in.mUnfilteredSteering;
    out.clutch = in.mUnfilteredClutch;
    out.throttle_filtered = in.mFilteredThrottle;
    out.brake_filtered = in.mFilteredBrake;
    out.steering_filtered = in.mFilteredSteering;
    out.clutch_filtered = in.mFilteredClutch;
    out.steering_shaft_torque = in.mSteeringShaftTorque;

    out.gear = in.mGear;
    out.engine_rpm = in.mEngineRPM;
    out.engine_torque = in.mEngineTorque;
    out.clutch_rpm = in.mClutchRPM;
    out.engine_water_temperature = in.mEngineWaterTemp;
    out.engine_oil_temperature = in.mEngineOilTemp;
    out.engine_overheating = in.mOverheating;
    out.turbo_boost_pressure = in.mTurboBoostPressure;
    out.state.ignition = in.mIgnitionStarter;
    out.anti_stall_active = in.mAntiStallActivated != 0;

    out.fuel = in.mFuel;
    out.state.fuel_capacity = in.mFuelCapacity;
    out.virtual_energy = in.mVirtualEnergy;
    out.battery_charge = in.mBatteryChargeFraction;
    out.state_of_charge = in.mSoC;
    out.regeneration_power = in.mRegen;
    out.electric_motor_torque = in.mElectricBoostMotorTorque;
    out.electric_motor_rpm = in.mElectricBoostMotorRPM;
    out.electric_motor_temperature = in.mElectricBoostMotorTemperature;
    out.electric_motor_water_temperature = in.mElectricBoostWaterTemperature;
    out.electric_motor_state = in.mElectricBoostMotorState;
    out.lift_and_coast_progress = in.mLiftAndCoastProgress;

    out.state.traction_control = in.mTC;
    out.state.traction_control_slip = in.mTCSlip;
    out.state.traction_control_cut = in.mTCCut;
    out.traction_control_active = in.mTCActive;
    out.state.abs = in.mABS;
    out.abs_active = in.mABSActive;
    out.state.engine_map = in.mMotorMap;
    // 0 is also what's reported for cars with no such control, or AI cars whose controls aren't known.
    if (in.mTCMax > 0) out.state.traction_control_max = in.mTCMax;
    if (in.mTCSlipMax > 0) out.state.traction_control_slip_max = in.mTCSlipMax;
    if (in.mTCCutMax > 0) out.state.traction_control_cut_max = in.mTCCutMax;
    if (in.mABSMax > 0) out.state.abs_max = in.mABSMax;
    if (in.mMotorMapMax > 0) out.state.engine_map_max = in.mMotorMapMax;
    if (in.mMigrationMax > 0) out.state.brake_migration_max = in.mMigrationMax;
    if (in.mFrontAntiSwayMax > 0) out.state.front_anti_roll_bar_max = in.mFrontAntiSwayMax;
    if (in.mRearAntiSwayMax > 0) out.state.rear_anti_roll_bar_max = in.mRearAntiSwayMax;
    if (in.mPhysicalSteeringWheelRange > 0) out.state.steering_wheel_range = in.mPhysicalSteeringWheelRange;
    if (in.mEngineMaxRPM > 0) out.state.engine_max_rpm = in.mEngineMaxRPM;
    out.state.max_gears = in.mMaxGears;
    out.state.brake_migration = in.mMigration;
    out.state.rear_brake_bias = in.mRearBrakeBias;
    out.state.front_anti_roll_bar = in.mFrontAntiSway;
    out.state.rear_anti_roll_bar = in.mRearAntiSway;
    out.state.speed_limiter_on = in.mSpeedLimiter != 0;
    out.speed_limiter_active = in.mSpeedLimiterActive;
    out.state.headlights = in.mHeadlights;
    out.state.wipers = in.mWiperState;
    out.state.scheduled_pit_stops = in.mScheduledStops;

    out.front_third_spring_deflection = in.mFront3rdDeflection;
    out.rear_third_spring_deflection = in.mRear3rdDeflection;
    out.front_wing_height = in.mFrontWingHeight;
    out.front_ride_height = in.mFrontRideHeight;
    out.rear_ride_height = in.mRearRideHeight;
    out.drag = in.mDrag;
    out.front_downforce = in.mFrontDownforce;
    out.rear_downforce = in.mRearDownforce;
    out.front_flap_active = in.mFrontFlapActivated != 0;
    out.rear_flap_active = in.mRearFlapActivated != 0;
    out.state.rear_flap_status = in.mRearFlapLegalStatus;

    out.state.parts_detached = in.mDetached;
    // The SDK doesn't say which dent is where. This is TinyPedal's order, a ring from the nose round the
    // car's left side, which hitting a wall with the nose, the tail and each corner agreed with
    out.state.body_damage_front = in.mDentSeverity[0];
    out.state.body_damage_front_left = in.mDentSeverity[1];
    out.state.body_damage_left = in.mDentSeverity[2];
    out.state.body_damage_rear_left = in.mDentSeverity[3];
    out.state.body_damage_rear = in.mDentSeverity[4];
    out.state.body_damage_rear_right = in.mDentSeverity[5];
    out.state.body_damage_right = in.mDentSeverity[6];
    out.state.body_damage_front_right = in.mDentSeverity[7];
    out.state.last_impact_time = in.mLastImpactET;
    out.state.last_impact_magnitude = in.mLastImpactMagnitude;
    out.state.last_impact_position_x = in.mLastImpactPos.x;
    out.state.last_impact_position_y = in.mLastImpactPos.y;
    out.state.last_impact_position_z = in.mLastImpactPos.z;

    for (std::size_t i = 0; i < std::size(out.wheels); ++i) {
        const TelemWheelV01& w = in.mWheel[i];
        bono_wheel_telemetry_s& o = out.wheels[i];
        o.suspension_deflection = w.mSuspensionDeflection;
        o.suspension_force = w.mSuspForce;
        o.ride_height = w.mRideHeight;
        o.wheel_vertical_position = w.mWheelYLocation;
        o.camber = w.mCamber;
        o.toe = w.mToe;
        o.brake_temperature = w.mBrakeTemp;
        o.brake_pressure = w.mBrakePressure;
        o.rotation_speed = w.mRotation;
        o.lateral_patch_velocity = w.mLateralPatchVel;
        o.longitudinal_patch_velocity = w.mLongitudinalPatchVel;
        o.lateral_ground_velocity = w.mLateralGroundVel;
        o.longitudinal_ground_velocity = w.mLongitudinalGroundVel;
        o.lateral_force = w.mLateralForce;
        o.longitudinal_force = w.mLongitudinalForce;
        o.tire_load = w.mTireLoad;
        o.sliding_fraction = w.mGripFract;
        o.surface_type = w.mSurfaceType;
        o.tire_pressure = w.mPressure;
        o.tire_surface_temperature_left = kelvin_to_celsius(w.mTemperature[0]);
        o.tire_surface_temperature_center = kelvin_to_celsius(w.mTemperature[1]);
        o.tire_surface_temperature_right = kelvin_to_celsius(w.mTemperature[2]);
        o.tire_inner_temperature_left = kelvin_to_celsius(w.mTireInnerLayerTemperature[0]);
        o.tire_inner_temperature_center = kelvin_to_celsius(w.mTireInnerLayerTemperature[1]);
        o.tire_inner_temperature_right = kelvin_to_celsius(w.mTireInnerLayerTemperature[2]);
        o.tire_carcass_temperature = kelvin_to_celsius(w.mTireCarcassTemperature);
        o.tire_optimal_temperature = w.mOptimalTemp;
        o.tire_wear = w.mWear;
        o.tire_vertical_deflection = w.mVerticalTireDeflection;
        o.tire_compound = w.mCompoundIndex;
        o.tire_compound_type = w.mCompoundType;
        o.tire_flat = w.mFlat;
        o.wheel_detached = w.mDetached;
    }
}

namespace {
    // The timing sectors of every LMU track.
    constexpr int LMU_SECTORS = 3;
    static_assert(LMU_SECTORS <= BONO_MAX_SECTORS);

    // LMU fills fixed-size char arrays; empty ones become NULL.
    template<std::size_t N>
    std::optional<std::string> text(const char (&chars)[N]) {
        const std::size_t length = strnlen(chars, N);
        if (length == 0) return std::nullopt;
        return std::string(chars, length);
    }

    // The telemetry-only text about a car, kept for its next standing: telemetry structs have no strings.
    struct CarContext {
        std::optional<std::string> front_compound;
        std::optional<std::string> rear_compound;
        // Whose it is: another car can take over a slot before its next telemetry update.
        std::optional<std::string> vehicle;
    };

    // LMU reports times it does not have yet as 0 or -1.
    std::optional<double> time_or_null(double seconds) {
        if (seconds > 0) return seconds;
        return std::nullopt;
    }

    // LMU's sector times are cumulative (sector 2 includes sector 1); this gives the sector on its own.
    std::optional<double> difference(double later, double earlier) {
        if (later > 0 && earlier > 0 && later > earlier) return later - earlier;
        return std::nullopt;
    }

    std::optional<std::string> game_phase(unsigned char phase) {
        switch (phase) {
            case 0:
                return "before_start";
            case 1:
                return "reconnaissance";
            case 2:
                return "grid_walk";
            case 3:
                return "formation_lap";
            case 4:
                return "countdown";
            case 5:
                return "green";
            case 6:
                return "full_course_yellow";
            case 7:
                return "stopped";
            case 8:
                return "over";
            case 9:
                return "paused";
            case 10:
                return "under_yellow";  // Per-car phases only, from here on.
            case 11:
                return "under_blue";
            default:
                return std::nullopt;
        }
    }

    bono_session_info_s convert(const ScoringInfoV01& in) {
        bono_session_info_s out;
        out.session_time = in.mCurrentET;
        out.time_remaining = in.mSessionTimeRemaining;
        out.time_of_day = in.mTimeOfDay;
        out.track = text(in.mTrackName);
        out.track_length = in.mLapDist;
        // mSession: 0 test day, 1-4 practice, 5-8 qualifying, 9 warmup, 10-13 race.
        if (in.mSession == 0) {
            out.session_type = "test";
        } else if (in.mSession >= 1 && in.mSession <= 4) {
            out.session_type = "practice";
            out.session_number = in.mSession;
        } else if (in.mSession >= 5 && in.mSession <= 8) {
            out.session_type = "qualifying";
            out.session_number = in.mSession - 4;
        } else if (in.mSession == 9) {
            out.session_type = "warmup";
        } else if (in.mSession >= 10 && in.mSession <= 13) {
            out.session_type = "race";
            out.session_number = in.mSession - 9;
        }
        out.phase = game_phase(in.mGamePhase);
        out.session_end_time = time_or_null(in.mEndET);
        // An unlimited lap count is reported as the largest long.
        if (in.mMaxLaps > 0 && in.mMaxLaps < LONG_MAX) out.max_laps = in.mMaxLaps;
        out.event_start_time_of_day = in.mStartET;
        out.vehicle_count = in.mNumVehicles;
        if (in.mMaxPlayers > 0) out.max_vehicles = in.mMaxPlayers;
        switch (in.mYellowFlagState) {
            case 0:
                out.full_course_yellow = "none";
                break;
            case 1:
                out.full_course_yellow = "pending";
                break;
            case 2:
                out.full_course_yellow = "pits_closed";
                break;
            case 3:
                out.full_course_yellow = "pit_lead_lap";
                break;
            case 4:
                out.full_course_yellow = "pits_open";
                break;
            case 5:
                out.full_course_yellow = "last_lap";
                break;
            case 6:
                out.full_course_yellow = "resume";
                break;
            case 7:
                out.full_course_yellow = "race_halt";
                break;
            default:
                break;
        }
        // LMU's API has room for three sectors only (mSectorFlag[3], mSector 0 to 2): every track has three.
        out.sector_count = LMU_SECTORS;
        // The SDK doesn't say what the flags hold, or which sector comes first ("so test"). In LMU's own telemetry
        // logs (their "Sector1 Flag" to "Sector3 Flag" are taken to be these) a clear sector is 11 and a yellow one
        // 1, and a car stopping in the first, second or third sector raises the third, first or second flag. They
        // also hold 2 and 3, whose meaning is unknown: those are left unknown, not clear.
        for (int i = 0; i < LMU_SECTORS; ++i)
            if (in.mSectorFlag[i] == 1 || in.mSectorFlag[i] == 11)
                out.sectors[(i + 1) % LMU_SECTORS].local_yellow = in.mSectorFlag[i] == 1;
        out.start_light = in.mStartLight;
        out.red_lights = in.mNumRedLights;
        out.in_realtime = in.mInRealtime;
        out.player_name = text(in.mPlayerName);
        out.server_name = text(in.mServerName);
        switch (in.mGameMode) {
            case 1:
                out.online_role = "server";
                break;
            case 2:
                out.online_role = "client";
                break;
            case 3:
                out.online_role = "server_and_client";
                break;
            default:
                break;
        }
        out.fixed_setup = in.mIsFixedSetup;
        out.rain = in.mRaining;
        out.cloud_darkness = in.mDarkCloud;
        out.cloud_coverage = in.mCloudCoverage;
        out.ambient_temperature = in.mAmbientTemp;
        out.track_temperature = in.mTrackTemp;
        out.wind_x = in.mWind.x;
        out.wind_y = in.mWind.y;
        out.wind_z = in.mWind.z;
        out.track_wetness_min = in.mMinPathWetness;
        out.track_wetness_max = in.mMaxPathWetness;
        out.track_wetness_average = in.mAvgPathWetness;
        out.track_grip_level = in.mTrackGripLevel;
        out.track_limits_steps_per_penalty = in.mTrackLimitsStepsPerPenalty;
        out.track_limits_steps_per_point = in.mTrackLimitsStepsPerPoint;
        return out;
    }

    bono_standing_s convert(const VehicleScoringInfoV01& in, double session_time) {
        bono_standing_s out;
        out.session_time = session_time;
        out.vehicle_id = in.mID;
        out.is_player = in.mIsPlayer;
        out.driver = text(in.mDriverName);
        out.vehicle = text(in.mVehicleName);
        out.vehicle_class = text(in.mVehicleClass);
        out.team = text(in.mPitGroup);
        out.position = in.mPlace;
        if (in.mQualification > 0) out.qualifying_position = in.mQualification;
        out.laps_completed = in.mTotalLaps;
        // LMU numbers sectors 1, 2, 0 (sector 3 is 0); telemetry uses zero-based 0, 1, 2.
        if (in.mSector >= 0 && in.mSector <= 2) out.sector = (in.mSector + 2) % 3;
        switch (in.mFinishStatus) {
            case 0:
                out.finish_status = "none";
                break;
            case 1:
                out.finish_status = "finished";
                break;
            case 2:
                out.finish_status = "dnf";
                break;
            case 3:
                out.finish_status = "disqualified";
                break;
            default:
                break;
        }
        out.lap_start_time = in.mLapStartET;
        out.last_lap_time = time_or_null(in.mLastLapTime);
        out.best_lap_time = time_or_null(in.mBestLapTime);
        // The best lap's sector 2 is cumulative like the others, though the SDK doesn't say so.
        bono_standing_sector_s* sectors = out.sectors;
        sectors[0].last_lap = time_or_null(in.mLastSector1);
        sectors[1].last_lap = difference(in.mLastSector2, in.mLastSector1);
        sectors[2].last_lap = difference(in.mLastLapTime, in.mLastSector2);
        sectors[0].best_lap = time_or_null(in.mBestLapSector1);
        sectors[1].best_lap = difference(in.mBestLapSector2, in.mBestLapSector1);
        sectors[2].best_lap = difference(in.mBestLapTime, in.mBestLapSector2);
        // mBestSector2 is the best of sectors 1 and 2 together, which says nothing of either alone.
        sectors[0].best = time_or_null(in.mBestSector1);
        sectors[0].current_lap = time_or_null(in.mCurSector1);
        sectors[1].current_lap = difference(in.mCurSector2, in.mCurSector1);
        out.laps_behind_leader = in.mLapsBehindLeader;
        out.laps_behind_next = in.mLapsBehindNext;
        out.pit_stops = in.mNumPitstops;
        out.penalties = in.mNumPenalties;
        out.in_pits = in.mInPits;
        switch (in.mPitState) {
            case 0:
                out.pit_state = "none";
                break;
            case 1:
                out.pit_state = "requested";
                break;
            case 2:
                out.pit_state = "entering";
                break;
            case 3:
                out.pit_state = "stopped";
                break;
            case 4:
                out.pit_state = "exiting";
                break;
            default:
                break;
        }
        out.in_garage = in.mInGarageStall;
        out.pit_lap_distance = in.mPitLapDist;
        switch (in.mControl) {
            case 0:
                out.control = "player";
                break;
            case 1:
                out.control = "ai";
                break;
            case 2:
                out.control = "remote";
                break;
            case 3:
                out.control = "replay";
                break;
            default:
                break;
        }
        // The car's own phase: the session phases, plus 9 for after the formation lap.
        out.phase = in.mIndividualPhase == 9 ? std::optional<std::string>("after_formation")
                                             : game_phase(in.mIndividualPhase);
        if (in.mFlag == 0) out.flag = "green";
        if (in.mFlag == 6) out.flag = "blue";
        out.under_yellow = in.mUnderYellow;
        out.lap_counts = in.mCountLapFlag >= 1;
        out.lap_time_counts = in.mCountLapFlag == 2;
        out.scored = in.mServerScored != 0;
        out.headlights = in.mHeadlights != 0;
        out.drs_active = in.mDRSState;
        out.attack_mode = in.mAttackMode;
        out.time_behind_leader = in.mTimeBehindLeader;
        out.time_behind_next = in.mTimeBehindNext;
        out.lap_distance = in.mLapDist;
        out.time_into_lap = in.mTimeIntoLap;
        out.estimated_lap_time = time_or_null(in.mEstimatedLapTime);
        out.fuel_fraction = in.mFuelFraction / 255.0;
        out.lateral_position = in.mPathLateral;
        out.track_edge = in.mTrackEdge;
        return out;
    }

    // What LMU's weather access adds to the weather in the scoring info.
    struct Weather {
        double cloudiness = 0.0;
        double wind_max_speed = 0.0;
    };

    class Plugin : public InternalsPluginV07 {
    public:
        ~Plugin() override {
            close();
        }

        // Every vehicle, not just the player's.
        long WantsTelemetryUpdates() override {
            return 2;
        }

        bool WantsScoringUpdates() override {
            return true;
        }

        // For reading the weather only: AccessWeather passes the current weather in, and returning false
        // leaves it unchanged.
        bool WantsWeatherAccess() override {
            return true;
        }

        bool AccessWeather(double /*track_node_size*/, WeatherControlInfoV01& info) override {
            std::lock_guard lock(_weather_mutex);
            _weather = Weather{.cloudiness = info.mCloudiness, .wind_max_speed = info.mWindMaxSpeed};
            return false;
        }

        // mPath[0] is LMU's UserData folder; it may be relative to the game's working folder.
        void SetEnvironment(const EnvironmentInfoV01& info) override {
            if (info.mPath[0] && *info.mPath[0]) {
                std::error_code ec;
                const std::filesystem::path user_data = std::filesystem::absolute(info.mPath[0], ec);
                if (!ec) _user_data = user_data;
            }
            // A database left from an earlier run (the game crashed) would look like a session to the app
            // until the next one starts.
            std::shared_lock lock(_recorder_mutex);
            if (!_recorder) {
                try {
                    const std::wstring dir = database_dir().native();
                    bono_lmu_remove_database(dir.data(), dir.size());
                } catch (...) {
                }
            }
        }

        // The database is created when the first session loads (while the pilot is still in the garage), not
        // when the game starts. It lives in UserData\bono, where the app and the skill's scripts look
        // for it while the game runs, holds a whole weekend, and is deleted when the game closes.
        // Each session is an epoch of its own (a recording just started is one already), so its laps,
        // standings and car state aren't taken for the last session's, even if the clock doesn't go back.
        void StartSession() override {
            {
                std::lock_guard lock(_contexts_mutex);
                _contexts.clear();
            }
            bool recording;
            {
                std::shared_lock lock(_recorder_mutex);
                recording = _recorder != nullptr;
            }
            start_recording();
            // Under the lock, as every use of the recorder is: closing takes it away and frees it
            std::shared_lock lock(_recorder_mutex);
            if (recording && _recorder) bono_lmu_begin_session(_recorder);
        }

        // A track loading is a new weekend (its sessions come and go without loading it again): the last
        // weekend's data goes, while the practice, qualifying and race of this one stay together.
        void Load() override {
            {
                std::shared_lock lock(_recorder_mutex);
                if (_recorder) bono_lmu_clear(_recorder);
            }
            std::lock_guard lock(_contexts_mutex);
            _contexts.clear();
        }

        // In case the plugin missed the session starting.
        void EnterRealtime() override {
            start_recording();
            set_realtime(true);
        }

        // The game may unload the player's car after this, so its damage stops being asked for. A session
        // ending counts too, in case realtime's end was missed.
        void ExitRealtime() override {
            set_realtime(false);
        }

        void EndSession() override {
            set_realtime(false);
        }

        void Shutdown() override {
            close();
        }

        // Stops recording and deletes the database. A reader that still has it open (the app only lets go once
        // Steam reports the game closed, which is after this) keeps it from being deleted: the app deletes it
        // once it has let go, and failing that the next run empties it.
        // Takes the recorder once running updates are done with it (new ones stop taking the lock), and closes it
        // outside the lock: closing waits for its threads, which updates shouldn't. Updates hold the lock briefly,
        // so one still held after a second most likely belongs to a thread the system ended as the game exits.
        // Then nothing is closed or freed, as that could wait on or free what that thread held: returns false,
        // and the plugin is left as it is. In case its threads still run, the DLL is pinned, so it stays loaded
        // until the game exits.
        bool close() {
            _closing = true;
            if (_abandoned) return false;
            bono_lmu_recorder* recorder;
            {
                std::unique_lock lock(_recorder_mutex, std::chrono::seconds(1));
                if (!lock) {
                    _abandoned = true;
                    HMODULE module;
                    GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                                       reinterpret_cast<LPCWSTR>(&bono_lmu_close), &module);
                    return false;
                }
                recorder = std::exchange(_recorder, nullptr);
            }
            if (recorder) bono_lmu_close(recorder);
            return true;
        }

        // Called on the game's simulation thread for every car, so only the updates the recorder keeps are
        // converted.
        void UpdateTelemetry(const TelemInfoV01& info) override {
            if (_closing) return;
            std::shared_lock lock(_recorder_mutex);
            if (!_recorder) return;
            const double speed = std::hypot(info.mLocalVel.x, info.mLocalVel.y, info.mLocalVel.z);
            if (!bono_lmu_wants_telemetry(_recorder, info.mID, info.mElapsedTime, speed)) return;
            {
                std::lock_guard lock(_contexts_mutex);
                CarContext& context = _contexts[info.mID];
                context.front_compound = text(info.mFrontTireCompoundName);
                context.rear_compound = text(info.mRearTireCompoundName);
                context.vehicle = text(info.mVehicleName);
            }
            bono_telemetry_s telemetry;
            convert(info, telemetry);
            bono_lmu_push_telemetry(_recorder, &telemetry);
        }

        // About five times a second.
        void UpdateScoring(const ScoringInfoV01& info) override {
            if (_closing) return;
            std::shared_lock lock(_recorder_mutex);
            if (!_recorder || !info.mVehicle) return;
            bono_session_info_s session = convert(info);
            {
                std::lock_guard lock(_weather_mutex);
                if (_weather) {
                    session.cloudiness = _weather->cloudiness;
                    session.wind_max_speed = _weather->wind_max_speed;
                }
            }
            std::vector<bono_standing_s> standings;
            standings.reserve(static_cast<std::size_t>(std::max(info.mNumVehicles, 0L)));
            for (long i = 0; i < info.mNumVehicles; ++i) {
                bono_standing_s standing = convert(info.mVehicle[i], info.mCurrentET);
                {
                    std::lock_guard lock(_contexts_mutex);
                    const auto context = _contexts.find(info.mVehicle[i].mID);
                    if (context != _contexts.end() && context->second.vehicle == text(info.mVehicle[i].mVehicleName)) {
                        standing.front_tire_compound_name = context->second.front_compound;
                        standing.rear_tire_compound_name = context->second.rear_compound;
                    }
                }
                standings.push_back(std::move(standing));
            }
            // Moves them out, leaving them empty.
            bono_lmu_push_scoring(_recorder, &session, standings.data(), standings.size());
        }

    private:
        std::filesystem::path database_dir() const {
            const std::filesystem::path user_data =
                    _user_data.empty() ? std::filesystem::absolute("UserData") : _user_data;
            return user_data / "bono";
        }

        void set_realtime(bool realtime) {
            std::shared_lock lock(_recorder_mutex);
            if (_recorder) bono_lmu_set_realtime(_recorder, realtime);
        }

        // A recorder that stopped on an error is replaced, so a failure costs a session rather than the rest of
        // the run. Updates wait meanwhile, which is at most a few file operations and starting the writer. None is
        // opened once closing started: nothing would close it.
        void start_recording() {
            std::unique_lock lock(_recorder_mutex);
            if (_closing) return;
            if (_recorder && bono_lmu_failed(_recorder)) bono_lmu_restart(_recorder);
            if (_recorder) return;
            try {
                const std::wstring dir = database_dir().native();
                // Null if it can't: nothing is recorded this run, and the game carries on.
                _recorder = bono_lmu_open(dir.data(), dir.size());
            } catch (...) {
            }
        }

        std::filesystem::path _user_data;
        // The game may call the updates on other threads than the rest: they use the recorder under a shared
        // lock, and it's only opened, restarted or closed under an exclusive one.
        std::shared_timed_mutex _recorder_mutex;
        bono_lmu_recorder* _recorder = nullptr;
        // See close().
        std::atomic<bool> _closing = false;
        std::atomic<bool> _abandoned = false;
        std::mutex _weather_mutex;
        std::optional<Weather> _weather;
        std::mutex _contexts_mutex;
        std::unordered_map<long, CarContext> _contexts;
    };
}  // namespace

// The functions LMU looks up when it loads a plugin DLL.
extern "C" {
__declspec(dllexport) const char* __cdecl GetPluginName() {
    return "bono";
}

__declspec(dllexport) PluginObjectType __cdecl GetPluginType() {
    return PO_INTERNALS;
}

// Must match the InternalsPluginV0x class the plugin derives from.
__declspec(dllexport) int __cdecl GetPluginVersion() {
    return 7;
}

__declspec(dllexport) PluginObject* __cdecl CreatePluginObject() {
    return new (std::nothrow) Plugin;
}

// A plugin that couldn't close is left as it is (see Plugin::close).
__declspec(dllexport) void __cdecl DestroyPluginObject(PluginObject* object) {
    Plugin* plugin = static_cast<Plugin*>(object);
    if (plugin && plugin->close()) delete plugin;
}
}
