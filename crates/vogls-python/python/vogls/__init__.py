"""
.. include:: ../README.md
   :start-line: 1
"""

from typing import Literal

import vogls.vogls as vgr

__all__ = [
    # simulation
    "World",
    "set_world",
    "get_world",
    "DesignBuilder",
    "ElaboratedDesign",
    "LoweredDesign",
    "Design",
    "State",
    "SignalHandle",
    "HandleOptions",
    "Bits",
    "HammingDistanceTrace",
    "HammingDistance",
    # analysis
    "Array",
    "Value",
    "welch_t_test",
    "mutual_information",
    "pearson_corr",
]


Bits = vgr.Bits
SignalHandle = vgr.SignalHandle
HammingDistanceTrace = vgr.HammingDistanceTrace

HandleOptions = Literal["r", "w", "rw"]
"""What a `SignalHandle` can do: read (`"r"`), write (`"w"`) or both (`"rw"`)."""

World = vgr.World
set_world = vgr.set_world
get_world = vgr.get_world

DesignBuilder = vgr.DesignBuilder
ElaboratedDesign = vgr.ElaboratedDesign
ElaboratedSignals = vgr.ElaboratedSignals
LoweredDesign = vgr.LoweredDesign
State = vgr.State
Design = vgr.Design
DesignSignals = vgr.DesignSignals

Array = vgr.Array
Value = vgr.Value
welch_t_test = vgr.welch_t_test
mutual_information = vgr.mutual_information
pearson_corr = vgr.pearson_corr
HammingDistance = vgr.HammingDistance
