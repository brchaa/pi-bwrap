#!/bin/sh

case $0 in
*/*) dir=${0%/*} ;;
*) dir=. ;;
esac
exec "$dir/bubblent" "${0##*/}" "$@"
